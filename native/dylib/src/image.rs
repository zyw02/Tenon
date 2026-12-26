//! GNU/Linux. The only unsafe dynamic linking code in the Rust-ABI host.
use crate::{Result, native_rules};
use object::{
    Object, ObjectSection, elf,
    read::{
        ReadCache,
        elf::{Dyn, ElfFile64, FileHeader, ProgramHeader, Sym},
    },
};
use plugin_abi::bridge;
use ring::digest;
use std::{
    ffi::{CStr, CString},
    fs::{self, File},
    io::{self, Read, Seek},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    ptr::NonNull,
};

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub(super) struct Image {
    file: File,
    device: u64,
    pub inode: u64,
}

pub(super) enum Entry {
    Service,
    Tool { shared: bool },
}

impl Image {
    pub fn prepare(
        source: File,
        length: u64,
        sha256: &[u8; 32],
        serial: u64,
        shared: bool,
        service: bool,
    ) -> Result<Self> {
        let name = CString::new(format!("aios-rust-{serial}")).unwrap();
        // SAFETY: NUL-terminated name. Only a successful descriptor is adopted.
        let fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        if fd < 0 {
            return Err(err(io::Error::last_os_error()));
        }
        // SAFETY: sole owner of the new fd.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let mut src = source.take(length.saturating_add(1));
        if io::copy(&mut src, &mut file).map_err(err)? != length {
            return Err("plugin size changed".into());
        }
        let flags =
            libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        // SAFETY: current descriptor and integer flags for F_ADD_SEALS.
        if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, flags) } != 0 {
            return Err(err(io::Error::last_os_error()));
        }
        file.rewind().map_err(err)?;
        let mut sha = digest::Context::new(&digest::SHA256);
        let mut buf = [0; 32768];
        loop {
            let n = file.read(&mut buf).map_err(err)?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
        }
        if sha.finish().as_ref() != sha256 {
            return Err("plugin SHA-256 mismatch".into());
        }
        // Only construct an Image after checking the sealed copy's SDK.
        // Handle::open needs this Image, including on the reload path.
        let entry = if service {
            Entry::Service
        } else {
            Entry::Tool { shared }
        };
        preflight(&file, entry)?;
        let stat = file.metadata().map_err(err)?;
        let image = Self {
            file,
            device: stat.dev(),
            inode: stat.ino(),
        };
        if image.mapped(None)? {
            return Err("unexpected preexisting mapping".into());
        }
        Ok(image)
    }

    // Inspect the same sealed, digest-verified bytes that dlopen will receive.
    #[cfg(feature = "services")]
    pub(super) fn contracts(&self) -> Result<Vec<plugin_abi::services::Shape>> {
        crate::services::read_contracts(&self.file).map_err(err)
    }

    fn path(&self) -> CString {
        CString::new(format!("/proc/self/fd/{}", self.file.as_raw_fd())).unwrap()
    }

    /// Match data as well as executable segments. Never rely on a path or
    /// compare an inode without its device. A partial read is not evidence.
    pub fn mapped(&self, address: Option<usize>) -> Result<bool> {
        let maps = fs::read("/proc/self/maps").map_err(err)?;
        if maps.last() != Some(&b'\n') {
            return Err("incomplete maps".into());
        }
        for line in maps.split(|b| *b == b'\n').filter(|s| !s.is_empty()) {
            let mut fields = line
                .split(u8::is_ascii_whitespace)
                .filter(|f| !f.is_empty());
            let mut next = || {
                std::str::from_utf8(fields.next().ok_or("truncated maps")?)
                    .map_err(|_| "invalid maps")
            };
            let range = next()?;
            let perm = next()?;
            let _offset = next()?;
            let (major, minor) = next()?.split_once(':').ok_or("invalid dev")?;
            let dev = libc::makedev(
                u32::from_str_radix(major, 16).map_err(err)?,
                u32::from_str_radix(minor, 16).map_err(err)?,
            );
            let inode = next()?.parse::<u64>().map_err(err)?;
            if dev != self.device || inode != self.inode {
                continue;
            }
            let Some(pc) = address else { return Ok(true) };
            let (lo, hi) = range.split_once('-').ok_or("invalid range")?;
            if perm.as_bytes().get(2) == Some(&b'x')
                && (usize::from_str_radix(lo, 16).map_err(err)?
                    ..usize::from_str_radix(hi, 16).map_err(err)?)
                    .contains(&pc)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(super) fn preflight(file: &File, entry: Entry) -> Result<()> {
    // Service callbacks can run on caller threads even with a dedicated owner.
    let shared = !matches!(entry, Entry::Tool { shared: false });
    let service = matches!(entry, Entry::Service);
    let data = ReadCache::new(file);
    let obj = ElfFile64::<object::LittleEndian, _>::parse(&data).map_err(err)?;
    let endian = obj.endian();
    if obj.elf_header().e_type(endian) != elf::ET_DYN || obj.section_by_name(".rustc").is_none() {
        return Err("expected Rust dylib".into());
    }
    let id = obj
        .section_by_name(".aios.rustabi")
        .ok_or("missing Rust SDK fingerprint")?
        .data()
        .map_err(err)?;
    // Check the plugin and the loaded SDK before passing setup state across
    // the plugin ABI. runtime_id keeps the SDK import in optimized hosts.
    if id != bridge::ID.as_bytes() || bridge::runtime_id() != bridge::ID {
        return Err("Rust SDK fingerprint mismatch".into());
    }
    let table = obj.elf_dynamic_symbol_table();
    // A persistent owner thread cannot certify that a TLS destructor ran.
    // Check the sealed bytes before dlopen (which itself runs constructors).
    let mut tls = shared
        && obj
            .elf_program_headers()
            .iter()
            .any(|p| p.p_type(endian) == elf::PT_TLS);
    let mut callbacks = false;
    let mut factory = false;
    let mut describes_services = false;
    for symbol in table.iter() {
        if shared {
            tls |= symbol.st_type() == elf::STT_TLS;
            let name = table.symbol_name(endian, symbol).map_err(err)?;
            callbacks |= matches!(
                name,
                b"__cxa_thread_atexit"
                    | b"__cxa_thread_atexit_impl"
                    | b"pthread_key_create"
                    | b"pthread_setspecific"
                    | b"pthread_create"
            );
        }
        if symbol.st_bind() == elf::STB_GNU_UNIQUE {
            return Err("unloadable symbols required".into());
        }
        if symbol.st_shndx(endian) != elf::SHN_UNDEF
            && symbol.st_type() == elf::STT_FUNC
            && matches!(symbol.st_bind(), elf::STB_GLOBAL | elf::STB_WEAK)
            && matches!(
                symbol.st_visibility(),
                elf::STV_DEFAULT | elf::STV_PROTECTED
            )
        {
            let name = table.symbol_name(endian, symbol).map_err(err)?;
            factory |= name == b"aios_rust_factory";
            describes_services |= name == b"aios_describe_v1";
        }
    }
    if !crate::gate::owner_allowed(shared, tls, callbacks) {
        return Err("service dispatch and shared owners forbid plugin TLS, private threads and exit callbacks".into());
    }
    if !factory {
        return Err("missing Rust factory".into());
    }
    // export_services! emits aios_describe_v1 even for an empty service
    // list. Reject a mismatched entry path before dlopen or the factory.
    if service != describes_services {
        return Err(if service {
            "expected a service image, got a text tool"
        } else {
            "cannot bind a service image as a text tool"
        }
        .into());
    }
    let mut sdk = false;
    let mut std_lib = false;
    for segment in obj.elf_program_headers() {
        let Some(entries) = segment.dynamic(endian, &data).map_err(err)? else {
            continue;
        };
        for entry in entries {
            match entry.tag32(endian).ok_or("unknown dynamic tag")? {
                elf::DT_NULL => break,
                elf::DT_FLAGS_1 if entry.d_val(endian) & u64::from(elf::DF_1_NODELETE) != 0 => {
                    return Err("NODELETE prevents unloading".into());
                }
                elf::DT_RPATH
                | elf::DT_RUNPATH
                | elf::DT_AUDIT
                | elf::DT_DEPAUDIT
                | elf::DT_AUXILIARY
                | elf::DT_FILTER => return Err("unsupported library resolution".into()),
                elf::DT_NEEDED => {
                    let name = table
                        .strings()
                        .get(entry.val32(endian).ok_or("bad offset")?)
                        .map_err(|_| "bad dependency")?;
                    match name {
                        b"libplugin_abi.so" => sdk = true,
                        n if n == bridge::STD.as_bytes() => std_lib = true,
                        b"libgcc_s.so.1"
                        | b"libc.so.6"
                        | b"libm.so.6"
                        | b"libdl.so.2"
                        | b"libpthread.so.0"
                        | b"librt.so.1"
                        | b"ld-linux-x86-64.so.2"
                        | b"ld-linux-aarch64.so.1" => (),
                        _ => {
                            return Err(format!(
                                "unsupported dependency {}",
                                String::from_utf8_lossy(name)
                            ));
                        }
                    }
                }
                _ => (),
            }
        }
    }
    if !sdk || !std_lib {
        return Err("expected shared Rust SDK and std".into());
    }
    Ok(())
}

/// No Drop. Only the supervisor may consume this handle, after joining.
pub(super) struct Handle(NonNull<libc::c_void>);
// SAFETY: glibc loader handles are transferable. Symbols never leave the owner.
unsafe impl Send for Handle {}

impl Handle {
    /// # Safety
    /// Only an audited plugin matching the current SDK and threading contract.
    pub unsafe fn open(image: &Image) -> Result<Self> {
        // SAFETY: Image::prepare verified the SDK before any constructor can
        // run. Its sealed approved bytes stay pinned until close or quarantine.
        let ptr = unsafe { libc::dlopen(image.path().as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        NonNull::new(ptr)
            .map(Self)
            .ok_or_else(|| link_error("dlopen"))
    }

    pub fn factory(&self, image: &Image) -> Result<bridge::Factory> {
        // SAFETY: live handle, static C string naming a Rust ABI symbol.
        let entry = unsafe { libc::dlsym(self.0.as_ptr(), c"aios_rust_factory".as_ptr()) };
        if entry.is_null() {
            return Err(link_error("factory"));
        }
        if !image.mapped(Some(entry as usize))? {
            return Err("foreign factory address".into());
        }
        // SAFETY: approved plugin exported this exact type using the same
        // compiler and shared SDK. The fingerprint alone cannot prove that.
        Ok(unsafe { std::mem::transmute::<*mut libc::c_void, bridge::Factory>(entry) })
    }

    pub fn close(permit: crate::supervisor::ClosePermit) -> Result<()> {
        let (handle, image) = permit.into_parts();
        // SAFETY: exclusive handle and permit supplied by the join supervisor.
        let ok = unsafe { libc::dlclose(handle.0.as_ptr()) } == 0;
        let evidence = image.mapped(None);
        if native_rules::released(ok, evidence.as_ref().ok().copied()) {
            Ok(())
        } else if !ok {
            Err(link_error("dlclose"))
        } else {
            evidence?;
            Err("dlclose succeeded but image still mapped".into())
        }
    }
}
/// Inspect the metadata export in a disposable build process. Do not unload
/// a library whose initializers may still own TLS. The worker exits next.
///
/// # Safety
/// Only for a trusted, freshly built local plugin with the SDK's exact export
/// signature. Never pass an incoming package or a live host's plugin here.
#[cfg(feature = "services")]
#[doc(hidden)]
pub unsafe fn describe_local_build(path: &std::path::Path) -> Result<()> {
    use std::{io::Write, os::unix::ffi::OsStrExt};
    extern "C" fn write(ptr: *const u8, size: usize) {
        if ptr.is_null() || size == 0 || size > 4 * 1024 * 1024 {
            return;
        }
        // SAFETY: the generated metadata export borrows a UTF-8 JSON buffer
        // for exactly this synchronous callback. No pointers escape.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
        if io::stdout().lock().write_all(bytes).is_err() {
            std::process::exit(1);
        }
    }
    let path = CString::new(path.as_os_str().as_bytes()).map_err(err)?;
    // SAFETY: the caller controls the freshly compiled source and this worker.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err(link_error("dlopen"));
    }
    // SAFETY: live handle and a static NUL-terminated symbol.
    let symbol = unsafe { libc::dlsym(handle, c"aios_describe_v1".as_ptr()) };
    if symbol.is_null() {
        return Err(link_error("plugin metadata export"));
    }
    type Describe = extern "C" fn(extern "C" fn(*const u8, usize));
    // SAFETY: the SDK macro exports exactly this C signature.
    let describe = unsafe { std::mem::transmute::<*mut libc::c_void, Describe>(symbol) };
    describe(write);
    Ok(())
}

fn link_error(op: &str) -> String {
    // SAFETY: immediately copy this thread's valid loader error, if any.
    unsafe {
        let msg = libc::dlerror();
        if msg.is_null() {
            return format!("{op} failed");
        }
        format!("{op}: {}", CStr::from_ptr(msg).to_string_lossy())
    }
}
