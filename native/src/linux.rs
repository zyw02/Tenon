//! The only dynamic-linker boundary. Each activation gets a different sealed
//! file, even when rolling back to bytes still in use by an earlier generation.
//! Keep the descriptor open until all mappings have demonstrably gone away.
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::ptr::NonNull;

use super::{Result, rules};
use plugin_native_abi::abi;
use ring::digest;

/// An anonymous, demand-paged reply area. A small response touches only the
/// pages it uses. Closing the lane returns the whole area to the OS instead of
/// leaving a 1 MiB allocation in the host allocator after every plugin stops.
pub(super) struct ReplyArea {
    ptr: NonNull<u8>,
    len: usize,
}

impl ReplyArea {
    pub fn new(len: usize) -> Result<Self> {
        if len == 0 || len > isize::MAX as usize {
            return Err("invalid native reply capacity".into());
        }
        // SAFETY: private, non-executable, zero-initialized anonymous pages.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io_error(io::Error::last_os_error()));
        }
        let Some(ptr) = NonNull::new(ptr.cast::<u8>()) else {
            // SAFETY: mmap succeeded at address zero, which Rust cannot borrow.
            unsafe {
                libc::munmap(ptr, len);
            }
            return Err("null native reply address".into());
        };
        Ok(Self { ptr, len })
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: unique borrow of an initialized region of exactly len bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for ReplyArea {
    fn drop(&mut self) {
        // SAFETY: no frame may outlive bytes(), and this is the sole owner.
        let status = unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
        assert_eq!(status, 0, "native reply area was not released");
    }
}

pub(super) struct Image {
    file: File,
    device: u64,
    pub inode: u64,
}

impl Image {
    pub fn copy(mut source: File, length: u64, hash: &str, serial: u64) -> Result<Self> {
        let name = std::ffi::CString::new(format!("aios-native-{serial}")).unwrap();
        // SAFETY: the C string lives through the syscall. Take ownership of a
        // successful descriptor exactly once.
        let fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        if fd < 0 {
            return Err(format!(
                "cannot create native image: {}",
                io::Error::last_os_error()
            ));
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        let mut sha = digest::Context::new(&digest::SHA256);
        let mut buf = [0u8; 32768];
        let mut left = length;
        while left > 0 {
            let chunk = left.min(buf.len() as u64) as usize;
            source.read_exact(&mut buf[..chunk]).map_err(io_error)?;
            sha.update(&buf[..chunk]);
            file.write_all(&buf[..chunk]).map_err(io_error)?;
            left -= chunk as u64;
        }
        let actual: String = sha
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if actual != hash || source.read(&mut buf[..1]).map_err(io_error)? != 0 {
            return Err("native code SHA-256 mismatch".into());
        }
        let seals =
            libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        // SAFETY: descriptor is open, F_ADD_SEALS takes integer flags.
        if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } != 0 {
            return Err(format!(
                "cannot seal native image: {}",
                io::Error::last_os_error()
            ));
        }
        let stat = file.metadata().map_err(io_error)?;
        let image = Self {
            file,
            device: stat.dev(),
            inode: stat.ino(),
        };
        preflight(&image.file)?;
        if image.mapped(None)? {
            return Err("unexpected existing mapping for new native image".into());
        }
        Ok(image)
    }

    /// Post-close evidence is the absence of *all* segments for this file,
    /// including non-executable data. Paths in maps may contain non-UTF8 bytes.
    pub fn mapped(&self, executable: Option<usize>) -> Result<bool> {
        let maps = fs::read("/proc/self/maps").map_err(io_error)?;
        mapped(&maps, self.device, self.inode, executable)
    }
}

/// Refuse known non-unloadable images *before* any initializer can run. This
/// does not certify the behavior of native code. The operator still owns trust.
fn preflight(file: &File) -> Result<()> {
    use object::elf;
    use object::read::{
        ReadCache,
        elf::{Dyn, ElfFile64, FileHeader, ProgramHeader, Sym},
    };
    let data = ReadCache::new(file);
    let object = ElfFile64::<object::LittleEndian, _>::parse(&data)
        .map_err(|e| format!("invalid native ELF: {e}"))?;
    let endian = object.endian();
    if object.elf_header().e_type(endian) != elf::ET_DYN {
        return Err("unsupported: expected ELF shared object".into());
    }
    let table = object.elf_dynamic_symbol_table();
    let mut found = false;
    for symbol in table.iter() {
        if symbol.st_bind() == elf::STB_GNU_UNIQUE {
            return Err("unsupported: native library has process-unique symbols".into());
        }
        if symbol.st_shndx(endian) != elf::SHN_UNDEF
            && symbol.st_type() == elf::STT_FUNC
            && table
                .symbol_name(endian, symbol)
                .is_ok_and(|name| name == abi::SYMBOL.to_bytes())
        {
            found = true;
        }
    }
    if !found {
        return Err("unsupported native ABI: missing aios_native_v1".into());
    }
    for segment in object.elf_program_headers() {
        let Some(entries) = segment.dynamic(endian, &data).map_err(|e| e.to_string())? else {
            continue;
        };
        for entry in entries {
            let tag = entry.tag32(endian).ok_or("invalid native dynamic tag")?;
            match tag {
                elf::DT_NULL => break,
                elf::DT_FLAGS_1 if entry.d_val(endian) & u64::from(elf::DF_1_NODELETE) != 0 => {
                    return Err("unsupported: NODELETE prevents native unloading".into());
                }
                elf::DT_RPATH
                | elf::DT_RUNPATH
                | elf::DT_AUDIT
                | elf::DT_DEPAUDIT
                | elf::DT_AUXILIARY
                | elf::DT_FILTER => {
                    return Err("unsupported native dependency search or injection".into());
                }
                elf::DT_NEEDED => {
                    let name = table
                        .strings()
                        .get(entry.val32(endian).ok_or("invalid dependency offset")?)
                        .map_err(|_| "invalid native library dependency")?;
                    if !matches!(
                        name,
                        b"libgcc_s.so.1"
                            | b"libc.so.6"
                            | b"libm.so.6"
                            | b"libdl.so.2"
                            | b"libpthread.so.0"
                            | b"librt.so.1"
                            | b"ld-linux-x86-64.so.2"
                            | b"ld-linux-aarch64.so.1"
                    ) {
                        return Err(format!(
                            "unsupported native library dependency: {}",
                            String::from_utf8_lossy(name)
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn io_error(e: io::Error) -> String {
    format!("native image I/O: {e}")
}

fn mapped(maps: &[u8], dev: u64, inode: u64, executable: Option<usize>) -> Result<bool> {
    const BAD: &str = "incomplete native mapping evidence";
    if maps.last() != Some(&b'\n') {
        return Err(BAD.into());
    }
    for line in maps.split(|byte| *byte == b'\n').filter(|l| !l.is_empty()) {
        let mut fields = line
            .split(u8::is_ascii_whitespace)
            .filter(|s| !s.is_empty());
        let mut next = || std::str::from_utf8(fields.next().ok_or(BAD)?).map_err(|_| BAD);
        let range = next()?;
        let perms = next()?;
        let _offset = next()?;
        let (major, minor) = next()?.split_once(':').ok_or(BAD)?;
        let device = libc::makedev(
            u32::from_str_radix(major, 16).map_err(|_| BAD)?,
            u32::from_str_radix(minor, 16).map_err(|_| BAD)?,
        );
        let number: u64 = next()?.parse().map_err(|_| BAD)?;
        if device != dev || number != inode {
            continue;
        }
        let Some(pc) = executable else {
            return Ok(true);
        };
        let (lo, hi) = range.split_once('-').ok_or(BAD)?;
        let lo = usize::from_str_radix(lo, 16).map_err(|_| BAD)?;
        let hi = usize::from_str_radix(hi, 16).map_err(|_| BAD)?;
        if perms.as_bytes().get(2) == Some(&b'x') && (lo..hi).contains(&pc) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Intentionally no automatic dlclose. A failed join, failed shutdown, or
/// unwinding host must keep the code available rather than risk a late jump.
pub(super) struct Handle(NonNull<libc::c_void>);

// SAFETY: GNU dlopen handles can be passed between threads. The worker returns
// the handle to its joiner, never a symbol or an object owned by the DSO.
unsafe impl Send for Handle {}

impl Handle {
    /// # Safety
    /// Only a trusted v1 DSO with the loader's lifetime contract may be opened.
    pub unsafe fn open(image: &Image) -> Result<Self> {
        let path =
            std::ffi::CString::new(format!("/proc/self/fd/{}", image.file.as_raw_fd())).unwrap();
        // SAFETY: the image is immutable, held open by the supervisor, and its
        // initializers are covered by Loader::load's trust requirement.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW) };
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(|| dl_error("dlopen"))
    }

    pub fn entry(&self, image: &Image) -> Result<abi::Entry> {
        // SAFETY: handle is live and SYMBOL is a static, terminated C string.
        let symbol = unsafe { libc::dlsym(self.0.as_ptr(), abi::SYMBOL.as_ptr()) };
        if symbol.is_null() {
            return Err(dl_error("unsupported native ABI"));
        }
        if !image.mapped(Some(symbol as usize))? {
            return Err("native entry outside the approved executable mapping".into());
        }
        // SAFETY: v1's symbol in a trusted artifact has exactly the C signature.
        // It is private to this thread and cannot escape to any caller.
        Ok(unsafe { std::mem::transmute::<*mut libc::c_void, abi::Entry>(symbol) })
    }

    pub fn close(self, image: &Image) -> Result<()> {
        // SAFETY: the supervisor receives this handle once, after worker join,
        // successful drain acknowledgement and the last image owner check.
        let ok = unsafe { libc::dlclose(self.0.as_ptr()) } == 0;
        let mapped = image.mapped(None);
        if rules::released(ok, mapped.as_ref().ok().copied()) {
            Ok(())
        } else if !ok {
            Err(dl_error("dlclose"))
        } else {
            mapped?;
            Err("dlclose completed but native code is still mapped".into())
        }
    }
}

fn dl_error(phase: &str) -> String {
    // SAFETY: use the thread's most recent loader message before the next call.
    let ptr = unsafe { libc::dlerror() };
    if ptr.is_null() {
        return format!("{phase} failed");
    }
    let message = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    format!("{phase}: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_identity_uses_device_and_inode_and_checks_all_segments() {
        let lines = b"1000-2000 r-xp 00000000 00:01 23 /memfd:one (deleted)\n\
                      3000-4000 r--p 00002000 00:02 23 /x\xff\n";
        let dev = libc::makedev(0, 1);
        assert!(mapped(lines, dev, 23, Some(0x1234)).unwrap());
        assert!(!mapped(lines, dev, 23, Some(0x2000)).unwrap());
        assert!(!mapped(lines, dev, 24, None).unwrap());
        assert!(mapped(lines, libc::makedev(0, 2), 23, None).unwrap());
        assert!(!mapped(lines, libc::makedev(0, 2), 23, Some(0x3123)).unwrap());
        assert!(mapped(b"truncated", dev, 23, None).is_err());
        assert!(mapped(b"bad record\n", dev, 23, None).is_err());
    }
}
