//! Sandboxed file and memory-mapping libc calls (`open/read/write/stat/mmap/opendir`...).
//!
//! File descriptors are real handles to files inside the app's private storage directory
//! (`/data/data/<package>` -> `set_storage_dir`). Paths outside it, and any `..`, are refused with
//! `ENOENT`; nothing on the host outside the sandbox is reachable. Relative paths resolve against
//! `/data/data/<package>`. fds 0/1/2 are the console: reads return EOF, writes go to the native log.
//!
//! Known limits: `mmap` of a file is a private copy (writes are not flushed back, `MAP_SHARED` with
//! `PROT_WRITE` is refused); `MAP_FIXED` is refused; no symlinks, no permissions model.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::arm64_guest::{Arm64AbiType as T, GuestMemory};
use crate::libc_shim::{LibcState, EINVAL, ENOMEM};
use crate::sandbox_fs::{host_path, StorageRoot};

const EPERM: u64 = 1;
const ENOENT: u64 = 2;
const EIO: u64 = 5;
const EBADF: u64 = 9;
const EACCES: u64 = 13;
const EEXIST: u64 = 17;
const ENOTDIR: u64 = 20;
const EISDIR: u64 = 21;
const ENOTSUP: u64 = 95;

const O_ACCMODE: u32 = 3;
const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_CREAT: u32 = 0x40;
const O_EXCL: u32 = 0x80;
const O_TRUNC: u32 = 0x200;
const O_APPEND: u32 = 0x400;

const MAP_SHARED: u64 = 0x01;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;
const PROT_READ: u64 = 1;
const PROT_WRITE: u64 = 2;
const PAGE: u64 = 4096;
/// `MAP_FAILED` is `(void*)-1`.
#[cfg_attr(not(test), allow(dead_code))]
const MAP_FAILED: u64 = u64::MAX;

pub const LIBC_FS_ABI: &[(&str, &[T], T)] = &[
    ("open", &[T::Pointer, T::I32, T::I32], T::I32),
    ("open64", &[T::Pointer, T::I32, T::I32], T::I32),
    ("__open_2", &[T::Pointer, T::I32], T::I32),
    ("close", &[T::I32], T::I32),
    ("read", &[T::I32, T::Pointer, T::U64], T::I64),
    ("__read_chk", &[T::I32, T::Pointer, T::U64, T::U64], T::I64),
    ("write", &[T::I32, T::Pointer, T::U64], T::I64),
    ("lseek", &[T::I32, T::I64, T::I32], T::I64),
    ("lseek64", &[T::I32, T::I64, T::I32], T::I64),
    ("fstat", &[T::I32, T::Pointer], T::I32),
    ("stat", &[T::Pointer, T::Pointer], T::I32),
    ("lstat", &[T::Pointer, T::Pointer], T::I32),
    ("ftruncate", &[T::I32, T::I64], T::I32),
    ("mkdir", &[T::Pointer, T::I32], T::I32),
    ("rename", &[T::Pointer, T::Pointer], T::I32),
    ("unlink", &[T::Pointer], T::I32),
    ("rmdir", &[T::Pointer], T::I32),
    ("access", &[T::Pointer, T::I32], T::I32),
    ("fcntl", &[T::I32, T::I32, T::U64], T::I32),
    ("mmap", &[T::Pointer, T::U64, T::I32, T::I32, T::I32, T::I64], T::Pointer),
    ("munmap", &[T::Pointer, T::U64], T::I32),
    ("opendir", &[T::Pointer], T::Pointer),
    ("readdir", &[T::Pointer], T::Pointer),
    ("closedir", &[T::Pointer], T::I32),
    ("mkstemp", &[T::Pointer], T::I32),
    ("mkstemps", &[T::Pointer, T::I32], T::I32),
];

pub fn handles(name: &str) -> bool {
    LIBC_FS_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

#[derive(Debug)]
pub struct Sandbox {
    pub root: StorageRoot,
    pub package: String,
}

#[derive(Debug)]
pub struct GuestFile {
    file: File,
    readable: bool,
    writable: bool,
    is_dir: bool,
}

#[derive(Debug)]
struct DirHandle {
    entries: Vec<(String, bool)>,
    next: usize,
    dirent: u64,
}

#[derive(Debug, Default)]
pub struct FsState {
    pub sandbox: Option<Sandbox>,
    files: HashMap<i32, GuestFile>,
    next_fd: i32,
    /// aligned guest address -> (heap base, mapped length)
    mmaps: HashMap<u64, (u64, usize)>,
    dirs: HashMap<u64, DirHandle>,
    next_dir: u64,
}

fn io_errno(error: &std::io::Error) -> u64 {
    match error.kind() {
        ErrorKind::NotFound => ENOENT,
        ErrorKind::PermissionDenied => EACCES,
        ErrorKind::AlreadyExists => EEXIST,
        ErrorKind::InvalidInput => EINVAL,
        _ => match error.raw_os_error() {
            Some(code) if (1..35).contains(&code) => code as u64,
            _ => EIO,
        },
    }
}

fn fail(state: &mut LibcState, memory: &mut GuestMemory, errno: u64) -> Result<u64, String> {
    crate::libc_shim::set_errno_pub(state, memory, errno)?;
    Ok(u64::MAX)
}

pub(crate) fn guest_string(memory: &GuestMemory, address: u64) -> Result<String, String> {
    let bytes = memory.read_c_string(address, 4096).map_err(|e| format!("path read failed: {e:?}"))?;
    String::from_utf8(bytes).map_err(|_| "path is not valid UTF-8".to_string())
}

pub(crate) fn to_host(fs: &FsState, guest: &str) -> Option<PathBuf> {
    let sandbox = fs.sandbox.as_ref()?;
    let absolute = if guest.starts_with('/') {
        guest.to_string()
    } else {
        format!("/data/data/{}/{}", sandbox.package, guest)
    };
    host_path(&sandbox.root, &sandbox.package, &absolute)
}

fn write_stat(memory: &mut GuestMemory, buffer: u64, metadata: &std::fs::Metadata) -> Result<(), String> {
    let mode: u32 = if metadata.is_dir() { 0o040755 } else { 0o100644 };
    let size = metadata.len() as i64;
    let seconds = |time: std::io::Result<std::time::SystemTime>| -> u64 {
        time.ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs())
    };
    let err = |e| format!("stat write failed: {e:?}");
    memory.fill(buffer, 128, 0).map_err(err)?;
    memory.write_u32(buffer + 16, mode).map_err(err)?;
    memory.write_u32(buffer + 20, 1).map_err(err)?;
    memory.write_u64(buffer + 48, size as u64).map_err(err)?;
    memory.write_u32(buffer + 56, 4096).map_err(err)?;
    memory.write_u64(buffer + 64, ((size as u64) + 511) / 512).map_err(err)?;
    memory.write_u64(buffer + 72, seconds(metadata.accessed())).map_err(err)?;
    memory.write_u64(buffer + 88, seconds(metadata.modified())).map_err(err)?;
    memory.write_u64(buffer + 104, seconds(metadata.modified())).map_err(err)?;
    Ok(())
}

/// Executes one file/mmap libc call. Returns the raw integer return value; failures return -1
/// (or null/`MAP_FAILED`) with `errno` set.
pub fn call(name: &str, args: &[u64], memory: &mut GuestMemory, state: &mut LibcState) -> Result<u64, String> {
    let arg = |index: usize| -> u64 { args.get(index).copied().unwrap_or(0) };
    match name {
        "open" | "open64" | "__open_2" => {
            let flags = arg(1) as u32;
            let path = guest_string(memory, arg(0))?;
            let Some(host) = to_host(&state.fs, &path) else {
                return fail(state, memory, ENOENT);
            };
            let access = flags & O_ACCMODE;
            let mut options = OpenOptions::new();
            options.read(access != O_WRONLY).write(access == O_WRONLY || access == O_RDWR);
            if flags & O_APPEND != 0 { options.append(true); }
            if flags & O_TRUNC != 0 && access != 0 { options.truncate(true); }
            if flags & O_CREAT != 0 {
                if flags & O_EXCL != 0 { options.create_new(true); } else { options.create(true); }
            }
            let is_dir = host.is_dir();
            let opened = if is_dir {
                if access != 0 { return fail(state, memory, EISDIR); }
                File::open(&host)
            } else {
                options.open(&host)
            };
            match opened {
                Ok(file) => {
                    let fs = &mut state.fs;
                    if fs.next_fd < 3 { fs.next_fd = 3; }
                    let fd = fs.next_fd;
                    fs.next_fd += 1;
                    fs.files.insert(fd, GuestFile {
                        file,
                        readable: access != O_WRONLY,
                        writable: access == O_WRONLY || access == O_RDWR,
                        is_dir,
                    });
                    Ok(fd as u64)
                }
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "mkstemp" | "mkstemps" => {
            // Replace the trailing run of 'X' with random digits, create the file
            // exclusively and open it read/write like POSIX mkstemp does.
            let suffix_len = if name == "mkstemps" { arg(1) as usize } else { 0 };
            let mut template = guest_string(memory, arg(0))?;
            if arg(0) == 0 || template.len() <= suffix_len {
                return fail(state, memory, EINVAL);
            }
            let x_start = template.len() - suffix_len;
            let mut x_count = 0usize;
            while x_count < x_start && template.as_bytes()[x_start - x_count - 1] == b'X' {
                x_count += 1;
            }
            if x_count == 0 { return fail(state, memory, EINVAL); }
            let prefix: String = template[..x_start - x_count].to_owned();
            let suffix: String = template[x_start..].to_owned();
            let mut opened_fd: Option<i32> = None;
            for _attempt in 0..100u32 {
                let digits: String = (0..x_count).map(|_| {
                    b"0123456789"[rand_digit() as usize] as char
                }).collect();
                let candidate = format!("{}{}{}", prefix, digits, suffix);
                let Some(host) = to_host(&state.fs, &candidate) else {
                    return fail(state, memory, ENOENT);
                };
                match std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&host) {
                    Ok(file) => {
                        let fs = &mut state.fs;
                        if fs.next_fd < 3 { fs.next_fd = 3; }
                        let fd = fs.next_fd;
                        fs.next_fd += 1;
                        fs.files.insert(fd, GuestFile {
                            file,
                            readable: true,
                            writable: true,
                            is_dir: false,
                        });
                        // Write the final path back so the caller sees the created name.
                        let bytes = candidate.as_bytes();
                        let mut patched = Vec::with_capacity(bytes.len() + 1);
                        patched.extend_from_slice(bytes);
                        patched.push(0);
                        let _ = memory.write_bytes(arg(0), &patched);
                        opened_fd = Some(fd);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => { let code = io_errno(&error); return fail(state, memory, code); }
                }
            }
            match opened_fd {
                Some(fd) => Ok(fd as u64),
                None => fail(state, memory, EEXIST),
            }
        }
        "close" => {
            let fd = arg(0) as i32;
            if (0..3).contains(&fd) { return Ok(0); }
            if state.fs.files.remove(&fd).is_some() { Ok(0) } else { fail(state, memory, EBADF) }
        }
        "read" | "__read_chk" => {
            let (fd, buffer, count) = (arg(0) as i32, arg(1), arg(2) as usize);
            if name == "__read_chk" && arg(2) > arg(3) {
                return Err(format!("FORTIFY: read of {} bytes into a {} byte buffer", arg(2), arg(3)));
            }
            if fd == 0 { return Ok(0); }
            let Some(entry) = state.fs.files.get_mut(&fd) else { return fail(state, memory, EBADF); };
            if entry.is_dir { return fail(state, memory, EISDIR); }
            if !entry.readable { return fail(state, memory, EBADF); }
            let mut data = vec![0u8; count.min(16 * 1024 * 1024)];
            match entry.file.read(&mut data) {
                Ok(read) => {
                    memory.write_bytes(buffer, &data[..read]).map_err(|e| format!("read buffer write failed: {e:?}"))?;
                    Ok(read as u64)
                }
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "write" => {
            let (fd, buffer, count) = (arg(0) as i32, arg(1), arg(2) as usize);
            let data = memory.read_bytes(buffer, count.min(16 * 1024 * 1024)).map_err(|e| format!("write buffer read failed: {e:?}"))?;
            if fd == 1 || fd == 2 {
                let tag = if fd == 1 { "stdout" } else { "stderr" };
                let pending = if fd == 1 { &mut state.stdout_pending } else { &mut state.stderr_pending };
                pending.extend_from_slice(&data);
                let mut lines = Vec::new();
                while let Some(newline) = pending.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=newline).collect();
                    lines.push(String::from_utf8_lossy(&line[..line.len() - 1]).into_owned());
                }
                for line in lines { state.push_log(format!("[{tag}] {line}")); }
                return Ok(data.len() as u64);
            }
            let Some(entry) = state.fs.files.get_mut(&fd) else { return fail(state, memory, EBADF); };
            if !entry.writable { return fail(state, memory, EBADF); }
            match entry.file.write_all(&data) {
                Ok(()) => Ok(data.len() as u64),
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "lseek" | "lseek64" => {
            let (fd, offset, whence) = (arg(0) as i32, arg(1) as i64, arg(2) as i32);
            let Some(entry) = state.fs.files.get_mut(&fd) else { return fail(state, memory, EBADF); };
            let target = match whence {
                0 if offset >= 0 => SeekFrom::Start(offset as u64),
                1 => SeekFrom::Current(offset),
                2 => SeekFrom::End(offset),
                _ => return fail(state, memory, EINVAL),
            };
            match entry.file.seek(target) {
                Ok(position) => Ok(position),
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "fstat" => {
            let Some(entry) = state.fs.files.get(&(arg(0) as i32)) else { return fail(state, memory, EBADF); };
            match entry.file.metadata() {
                Ok(metadata) => { write_stat(memory, arg(1), &metadata)?; Ok(0) }
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "stat" | "lstat" => {
            let path = guest_string(memory, arg(0))?;
            let Some(host) = to_host(&state.fs, &path) else { return fail(state, memory, ENOENT); };
            match std::fs::metadata(&host) {
                Ok(metadata) => { write_stat(memory, arg(1), &metadata)?; Ok(0) }
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "ftruncate" => {
            let (fd, length) = (arg(0) as i32, arg(1) as i64);
            let Some(entry) = state.fs.files.get(&fd) else { return fail(state, memory, EBADF); };
            if length < 0 || !entry.writable { return fail(state, memory, EINVAL); }
            match entry.file.set_len(length as u64) {
                Ok(()) => Ok(0),
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "mkdir" | "unlink" | "rmdir" | "access" => {
            let path = guest_string(memory, arg(0))?;
            let Some(host) = to_host(&state.fs, &path) else { return fail(state, memory, ENOENT); };
            let result = match name {
                "mkdir" => std::fs::create_dir(&host),
                "rmdir" => std::fs::remove_dir(&host),
                "unlink" => if host.is_dir() { return fail(state, memory, EISDIR) } else { std::fs::remove_file(&host) },
                _ => std::fs::metadata(&host).map(|_| ()),
            };
            match result {
                Ok(()) => Ok(0),
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "rename" => {
            let (from, to) = (guest_string(memory, arg(0))?, guest_string(memory, arg(1))?);
            let (Some(from), Some(to)) = (to_host(&state.fs, &from), to_host(&state.fs, &to)) else {
                return fail(state, memory, ENOENT);
            };
            match std::fs::rename(from, to) {
                Ok(()) => Ok(0),
                Err(error) => { let code = io_errno(&error); fail(state, memory, code) }
            }
        }
        "fcntl" => match arg(1) as i32 {
            1 | 3 => Ok(0),          // F_GETFD / F_GETFL: no close-on-exec, flags not tracked
            2 | 4 => Ok(0),          // F_SETFD / F_SETFL accepted
            _ => fail(state, memory, EINVAL),
        },
        "mmap" => {
            let (hint, length, prot, flags, fd, offset) = (arg(0), arg(1), arg(2), arg(3), arg(4) as i32, arg(5));
            if length == 0 { return fail(state, memory, EINVAL); }
            let anonymous = flags & MAP_ANONYMOUS != 0;
            if !anonymous && flags & MAP_SHARED != 0 && prot & PROT_WRITE != 0 {
                return fail(state, memory, ENOTSUP);
            }
            // MAP_FIXED: only supported as an anonymous re-map of a span that
            // already lives inside a virtual reservation (allocator commit
            // pattern); anything else keeps the honest refusal.
            if flags & MAP_FIXED != 0 {
                let address = arg(0);
                let protection = crate::arm64_guest::MemoryProtection {
                    readable: prot & PROT_READ != 0,
                    writable: prot & PROT_WRITE != 0,
                    executable: false,
                };
                if anonymous && address != 0 && memory.remap_virtual_anonymous(address, length as usize, protection) {
                    let line = format!("[mmap] MAP_FIXED anon → {address:#x} (len={length:#x}, prot={prot:#x})");
                    memory.record_native_call(&format!(
                        "abi:mmap(hint={hint:#x},len={length:#x},prot={prot:#x},flags={flags:#x},fd={fd},anon={anonymous})→{address:#x}(virtual,MAP_FIXED)"
                    ));
                    state.push_log(line);
                    return Ok(address);
                }
                return fail(state, memory, ENOTSUP);
            }
            // PROT_NONE reservations and large anonymous maps go to the
            // lazily-committed virtual layer: real mmap only reserves address
            // space, and Unity-style allocators reserve half a gigabyte at
            // startup, which must not be served from (or zero-filled in) the
            // eager guest heap.
            let prot_none = prot == 0;
            let large_anonymous = anonymous && length as usize >= 32 * 1024 * 1024;
            if prot_none || large_anonymous {
                let protection = crate::arm64_guest::MemoryProtection {
                    readable: prot & PROT_READ != 0,
                    writable: prot & PROT_WRITE != 0,
                    executable: false,
                };
                let (used, total) = memory.heap_usage();
                return match memory.reserve_virtual(length as usize, protection) {
                    Ok(address) => {
                        let line = format!("[mmap] anon → {address:#x} (len={length:#x}, prot={prot:#x}, flags={flags:#x}, hint={hint:#x}, virtual)");
                        memory.record_native_call(&format!(
                            "abi:mmap(hint={hint:#x},len={length:#x},prot={prot:#x},flags={flags:#x},fd={fd},anon={anonymous})→{address:#x}(virtual,heap={used:#x}/{total:#x})"
                        ));
                        state.push_log(line);
                        Ok(address)
                    }
                    Err(_) => {
                        let line = format!("[mmap] FAILED ENOMEM (len={length:#x}, prot={prot:#x}, flags={flags:#x}, hint={hint:#x}, virtual)");
                        memory.record_native_call(&format!(
                            "abi:mmap(hint={hint:#x},len={length:#x},prot={prot:#x},flags={flags:#x},fd={fd},anon={anonymous})→ENOMEM(virtual,heap={used:#x}/{total:#x})"
                        ));
                        state.push_log(line);
                        fail(state, memory, ENOMEM)
                    }
                };
            }
            let size = usize::try_from(length).map_err(|_| "mmap length overflow".to_string())?;
            let contents = if anonymous {
                None
            } else {
                let Some(entry) = state.fs.files.get_mut(&fd) else { return fail(state, memory, EBADF); };
                let mut data = vec![0u8; size];
                let restore = entry.file.stream_position().map_err(|e| e.to_string())?;
                entry.file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
                let mut filled = 0;
                while filled < size {
                    match entry.file.read(&mut data[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(_) => break,
                    }
                }
                entry.file.seek(SeekFrom::Start(restore)).map_err(|e| e.to_string())?;
                Some(data)
            };
            let span = size.checked_add(PAGE as usize).ok_or("mmap length overflow")?;
            let (used, total) = memory.heap_usage();
            let base = match memory.heap_allocate(span) {
                Ok(base) => base,
                Err(_) => {
                    // Fault attribution: name the failed request and the heap state
                    // so a following guest crash (MAP_FAILED deref) is diagnosable.
                    let line = format!("[mmap] FAILED ENOMEM (len={length:#x}, prot={prot:#x}, flags={flags:#x}, hint={hint:#x}, heap)");
                    memory.record_native_call(&format!(
                        "abi:mmap(hint={hint:#x},len={length:#x},prot={prot:#x},flags={flags:#x},fd={fd},anon={anonymous})→ENOMEM(heap={used:#x}/{total:#x})"
                    ));
                    state.push_log(line);
                    return fail(state, memory, ENOMEM);
                }
            };
            let aligned = (base + PAGE - 1) & !(PAGE - 1);
            if !anonymous {
                state.push_log(format!("[mmap] file fd={fd} → {aligned:#x} (len={length:#x}, prot={prot:#x}, heap)"));
            } else {
                state.push_log(format!("[mmap] anon → {aligned:#x} (len={length:#x}, prot={prot:#x}, hint={hint:#x}, heap)"));
            }
            memory.record_native_call(&format!(
                "abi:mmap(hint={hint:#x},len={length:#x},prot={prot:#x},flags={flags:#x},fd={fd},anon={anonymous})→{aligned:#x}(heap={used:#x}/{total:#x})"
            ));
            if let Some(data) = contents {
                memory.write_bytes(aligned, &data).map_err(|e| format!("mmap copy failed: {e:?}"))?;
            }
            state.fs.mmaps.insert(aligned, (base, size));
            Ok(aligned)
        }
        "munmap" => {
            let (address, length) = (arg(0), arg(1) as usize);
            // Virtual reservations (PROT_NONE / large anonymous maps) unmap by
            // dropping materialized pages and splitting the reservation.
            if memory.unmap_virtual(address, length) {
                memory.record_native_call(&format!("abi:munmap({address:#x},len={length:#x})→virtual"));
                state.push_log(format!("[munmap] {address:#x} (len={length:#x}, virtual)"));
                return Ok(0);
            }
            match state.fs.mmaps.get(&address).copied() {
                Some((base, size)) if length == size => {
                    state.fs.mmaps.remove(&address);
                    memory.heap_free(base).map_err(|e| format!("munmap free failed: {e:?}"))?;
                    Ok(0)
                }
                // Partial unmaps are not modelled; report the real error instead of leaking silently.
                _ => fail(state, memory, EINVAL),
            }
        }
        "opendir" => {
            let path = guest_string(memory, arg(0))?;
            let Some(host) = to_host(&state.fs, &path) else {
                crate::libc_shim::set_errno_pub(state, memory, ENOENT)?;
                return Ok(0);
            };
            if !host.exists() { crate::libc_shim::set_errno_pub(state, memory, ENOENT)?; return Ok(0); }
            if !host.is_dir() { crate::libc_shim::set_errno_pub(state, memory, ENOTDIR)?; return Ok(0); }
            let mut entries = vec![(".".to_string(), true), ("..".to_string(), true)];
            match std::fs::read_dir(&host) {
                Ok(listing) => {
                    for item in listing.flatten() {
                        let is_dir = item.file_type().map_or(false, |t| t.is_dir());
                        entries.push((item.file_name().to_string_lossy().into_owned(), is_dir));
                    }
                }
                Err(error) => { let code = io_errno(&error); crate::libc_shim::set_errno_pub(state, memory, code)?; return Ok(0); }
            }
            let handle = memory.heap_allocate(16).map_err(|e| format!("opendir alloc failed: {e:?}"))?;
            let dirent = memory.heap_allocate(280).map_err(|e| format!("opendir alloc failed: {e:?}"))?;
            state.fs.next_dir += 1;
            state.fs.dirs.insert(handle, DirHandle { entries, next: 0, dirent });
            Ok(handle)
        }
        "readdir" => {
            let Some(dir) = state.fs.dirs.get_mut(&arg(0)) else { return Ok(0); };
            let Some((entry, is_dir)) = dir.entries.get(dir.next).cloned() else { return Ok(0); };
            dir.next += 1;
            let dirent = dir.dirent;
            let err = |e| format!("readdir write failed: {e:?}");
            memory.fill(dirent, 280, 0).map_err(err)?;
            memory.write_u64(dirent, dir.next as u64).map_err(err)?; // d_ino
            memory.write_u64(dirent + 8, dir.next as u64).map_err(err)?; // d_off
            memory.write_u16(dirent + 16, 280).map_err(err)?; // d_reclen
            memory.write_u8(dirent + 18, if is_dir { 4 } else { 8 }).map_err(err)?; // DT_DIR / DT_REG
            let bytes = entry.as_bytes();
            let length = bytes.len().min(255);
            memory.write_bytes(dirent + 19, &bytes[..length]).map_err(err)?;
            Ok(dirent)
        }
        "closedir" => match state.fs.dirs.remove(&arg(0)) {
            Some(dir) => {
                memory.heap_free(dir.dirent).map_err(|e| format!("closedir free failed: {e:?}"))?;
                memory.heap_free(arg(0)).map_err(|e| format!("closedir free failed: {e:?}"))?;
                Ok(0)
            }
            None => fail(state, memory, EBADF),
        },
        other => Err(format!("{other} is not a libc_fs function")),
    }
}

#[allow(dead_code)]
const _UNUSED: u64 = EPERM;

fn rand_digit() -> u8 {
    // Simple xorshift off the clock; mkstemp only needs unpredictable names.
    static STATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut value = STATE.load(std::sync::atomic::Ordering::Relaxed);
    if value == 0 {
        value = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64).unwrap_or(0x9E3779B97F4A7C15) | 1;
    }
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    STATE.store(value, std::sync::atomic::Ordering::Relaxed);
    (value % 10) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libc_shim::{call as shim_call, SharedLibcState};
    use std::sync::{Arc, Mutex};

    struct Env {
        memory: GuestMemory,
        state: SharedLibcState,
        dir: PathBuf,
    }

    fn env(tag: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("stride-libc-fs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut memory = GuestMemory::new(0x1000, 128).unwrap();
        memory.configure_heap(1 << 20).unwrap();
        let state = Mutex::new(LibcState::default());
        state.lock().unwrap().fs.sandbox = Some(Sandbox {
            root: Arc::new(Mutex::new(Some(dir.clone()))),
            package: "com.test.app".into(),
        });
        Env { memory, state, dir }
    }

    impl Env {
        fn text(&mut self, text: &str) -> u64 {
            let address = self.memory.heap_allocate(text.len() + 1).unwrap();
            self.memory.write_bytes(address, text.as_bytes()).unwrap();
            address
        }
        fn buf(&mut self, size: usize) -> u64 {
            self.memory.heap_allocate(size).unwrap()
        }
        fn c(&mut self, name: &str, args: &[u64]) -> u64 {
            shim_call(name, args, &mut self.memory, &self.state).unwrap()
        }
        fn errno(&mut self) -> u32 {
            let cell = self.c("__errno", &[]);
            self.memory.read_u32(cell).unwrap()
        }
    }

    const RDWR_CREATE: u64 = (O_RDWR | O_CREAT) as u64;

    #[test]
    fn every_fs_function_is_dispatchable() {
        let mut e = env("dispatch");
        for (name, args, _) in LIBC_FS_ABI {
            let zeros = vec![0u64; args.len()];
            if let Err(message) = shim_call(name, &zeros, &mut e.memory, &e.state) {
                assert!(!message.contains("not a libc"), "{name}: {message}");
            }
        }
    }

    #[test]
    fn files_round_trip_through_real_descriptors_inside_the_sandbox() {
        let mut e = env("roundtrip");
        let path = e.text("/data/data/com.test.app/files/note.txt");
        let parent = e.text("/data/data/com.test.app/files");
        assert_eq!(e.c("mkdir", &[parent, 0o755]), 0);
        let fd = e.c("open", &[path, RDWR_CREATE, 0o644]);
        assert!(fd >= 3);
        let data = e.text("hello world");
        assert_eq!(e.c("write", &[fd, data, 11]), 11);
        assert_eq!(e.c("lseek", &[fd, 6, 0]), 6);
        let out = e.buf(16);
        assert_eq!(e.c("read", &[fd, out, 16]), 5);
        assert_eq!(e.memory.read_c_string(out, 16).unwrap(), b"world");
        let st = e.buf(128);
        assert_eq!(e.c("fstat", &[fd, st]), 0);
        assert_eq!(e.memory.read_u64(st + 48).unwrap(), 11);
        assert_eq!(e.memory.read_u32(st + 16).unwrap() & 0o170000, 0o100000);
        assert_eq!(e.c("ftruncate", &[fd, 5]), 0);
        assert_eq!(e.c("close", &[fd]), 0);
        assert_eq!(std::fs::read(e.dir.join("files/note.txt")).unwrap(), b"hello");
        assert_eq!(e.c("close", &[fd]) as i64, -1, "double close is EBADF");
        assert_eq!(e.errno(), EBADF as u32);
    }

    #[test]
    fn paths_outside_the_sandbox_and_traversal_are_refused() {
        let mut e = env("escape");
        for path in ["/etc/passwd", "/data/data/other.pkg/x", "/data/data/com.test.app/../../escape", "/proc/self/maps"] {
            let p = e.text(path);
            assert_eq!(e.c("open", &[p, 0, 0]) as i64, -1, "{path}");
            assert_eq!(e.errno(), ENOENT as u32, "{path}");
            let st = e.buf(128);
            assert_eq!(e.c("stat", &[p, st]) as i64, -1, "{path}");
        }
        let missing = e.text("/data/data/com.test.app/missing");
        assert_eq!(e.c("open", &[missing, 0, 0]) as i64, -1);
        assert_eq!(e.errno(), ENOENT as u32);
        let excl = e.text("/data/data/com.test.app/x");
        assert!(e.c("open", &[excl, RDWR_CREATE | O_EXCL as u64, 0o600]) >= 3);
        assert_eq!(e.c("open", &[excl, RDWR_CREATE | O_EXCL as u64, 0o600]) as i64, -1);
        assert_eq!(e.errno(), EEXIST as u32);
    }

    #[test]
    fn relative_paths_resolve_against_the_app_directory_and_directories_list() {
        let mut e = env("dirs");
        let rel = e.text("rel.bin");
        let fd = e.c("open", &[rel, RDWR_CREATE, 0o644]);
        assert!(fd >= 3);
        assert!(e.dir.join("rel.bin").exists());
        e.c("close", &[fd]);
        let root = e.text("/data/data/com.test.app");
        let dir = e.c("opendir", &[root]);
        assert_ne!(dir, 0);
        let mut names = Vec::new();
        loop {
            let entry = e.c("readdir", &[dir]);
            if entry == 0 { break; }
            names.push(String::from_utf8(e.memory.read_c_string(entry + 19, 256).unwrap()).unwrap());
        }
        names.sort();
        assert_eq!(names, vec![".", "..", "rel.bin"]);
        assert_eq!(e.c("closedir", &[dir]), 0);
        let file = e.text("/data/data/com.test.app/rel.bin");
        assert_eq!(e.c("opendir", &[file]), 0);
        assert_eq!(e.errno(), ENOTDIR as u32);
        let new_name = e.text("/data/data/com.test.app/renamed.bin");
        assert_eq!(e.c("rename", &[file, new_name]), 0);
        assert_eq!(e.c("access", &[file, 0]) as i64, -1);
        assert_eq!(e.c("unlink", &[new_name]), 0);
    }

    #[test]
    fn prot_none_and_large_anonymous_mmaps_use_virtual_reservations() {
        // The Unity allocator startup pattern: a ~512 MiB PROT_NONE
        // address-space reservation that must not consume the 1 MiB test heap.
        let mut e = env("mmap-virtual");
        let none = e.c("mmap", &[0, 0x2000_0000, 0, 0x22, (-1i32) as u32 as u64, 0]);
        assert_ne!(none, MAP_FAILED, "PROT_NONE reservation must succeed");
        // PROT_NONE: touching it faults (real mmap semantics).
        assert!(e.memory.read_u8(none + 0x40).is_err());
        // mprotect commits a slice to RW (the allocator commit pattern; the
        // bionic-level mprotect dispatch is covered by protect_virtual tests).
        assert!(e.memory.protect_virtual(none, 0x2000, crate::arm64_guest::MemoryProtection {
            readable: true, writable: true, executable: false,
        }));
        e.memory.write_u64(none + 0x100, 0x1234_5678_9ABC_DEF0).unwrap();
        assert_eq!(e.memory.read_u64(none + 0x100).unwrap(), 0x1234_5678_9ABC_DEF0);
        // Large (>= 32 MiB) RW anonymous maps also go virtual.
        let big = e.c("mmap", &[0, 64 * 1024 * 1024, 3, 0x22, (-1i32) as u32 as u64, 0]);
        assert_ne!(big, MAP_FAILED);
        assert_eq!(e.memory.read_u64(big).unwrap(), 0);
        e.memory.write_u32(big + 0x10, 7).unwrap();
        assert_eq!(e.memory.read_u32(big + 0x10).unwrap(), 7);
        // MAP_FIXED anonymous re-map inside the reservation gives fresh zeros.
        assert_eq!(e.c("mmap", &[big, 0x1000, 3, 0x32, (-1i32) as u32 as u64, 0]), big);
        assert_eq!(e.memory.read_u32(big + 0x10).unwrap(), 0);
        // munmap of the virtual ranges succeeds.
        assert_eq!(e.c("munmap", &[none, 0x2000_0000]), 0);
        assert!(e.memory.read_u64(none + 0x100).is_err());
        // Small anonymous maps keep using the eager heap (existing semantics).
        let small = e.c("mmap", &[0, 100, 3, 0x22, (-1i32) as u32 as u64, 0]);
        assert_ne!(small, MAP_FAILED);
    }

    #[test]
    fn mmap_gives_page_aligned_private_copies_and_munmap_releases_them() {
        let mut e = env("mmap");
        let path = e.text("/data/data/com.test.app/blob");
        let fd = e.c("open", &[path, RDWR_CREATE, 0o644]);
        let data = e.text("ABCDEFGH");
        e.c("write", &[fd, data, 8]);
        let map = e.c("mmap", &[0, 8, 1, 2, fd, 0]); // PROT_READ, MAP_PRIVATE
        assert_ne!(map, MAP_FAILED);
        assert_eq!(map & 4095, 0);
        assert_eq!(e.memory.read_bytes(map, 8).unwrap(), b"ABCDEFGH");
        assert_eq!(e.c("munmap", &[map, 8]), 0);
        assert_eq!(e.c("munmap", &[map, 8]) as i64, -1, "second munmap is EINVAL");
        let anon = e.c("mmap", &[0, 100, 3, 0x22, (-1i32) as u32 as u64, 0]);
        assert_eq!(anon & 4095, 0);
        assert_eq!(e.memory.read_u64(anon).unwrap(), 0, "anonymous memory is zeroed");
        assert_eq!(e.c("mmap", &[0, 8, 3, 0x11, fd, 0]), MAP_FAILED, "MAP_SHARED write is refused");
        assert_eq!(e.errno(), ENOTSUP as u32);
        assert_eq!(e.c("mmap", &[0x1000, 8, 3, 0x32, (-1i32) as u32 as u64, 0]), MAP_FAILED, "MAP_FIXED");
        assert_eq!(e.c("mmap", &[0, 0, 3, 0x22, (-1i32) as u32 as u64, 0]), MAP_FAILED, "zero length");
    }

    #[test]
    fn console_descriptors_feed_the_native_log_and_never_touch_the_host() {
        let mut e = env("console");
        let line = e.text("from native\npartial");
        assert_eq!(e.c("write", &[1, line, 19]), 19);
        let err = e.text("oops\n");
        assert_eq!(e.c("write", &[2, err, 5]), 5);
        let lines: Vec<String> = e.state.lock().unwrap().log_lines.iter().cloned().collect();
        assert_eq!(lines, vec!["[stdout] from native", "[stderr] oops"]);
        let buffer = e.buf(8);
        assert_eq!(e.c("read", &[0, buffer, 8]), 0, "stdin is EOF");
        assert_eq!(e.c("close", &[1]), 0);
    }

    #[test]
    fn without_a_storage_directory_nothing_exists() {
        let mut e = env("nosandbox");
        e.state.lock().unwrap().fs.sandbox = None;
        let path = e.text("/data/data/com.test.app/a");
        assert_eq!(e.c("open", &[path, RDWR_CREATE, 0o644]) as i64, -1);
        assert_eq!(e.errno(), ENOENT as u32);
    }

    #[test]
    fn fortified_read_rejects_oversized_requests() {
        let mut e = env("readchk");
        let buffer = e.buf(8);
        let result = shim_call("__read_chk", &[3, buffer, 64, 8], &mut e.memory, &e.state);
        assert!(result.is_err());
    }
}
