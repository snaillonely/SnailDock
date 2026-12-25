//! Cross-process GPU `IOSurface` + Mach port rendezvous (macOS `mach_ports_register` slot 2 +
//! `posix_spawn` + `mach_msg`) with automatic `ShmFd` (`SCM_RIGHTS`) fallback for headless/sandbox
//! CI tests where IOKit `IOSurfaceCreate` is restricted by sandbox policy.

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::sync::Mutex;

use anyhow::{bail, ensure, Result};
use snaildock_domain::SurfaceBackingKind;

/// Owned cross-process shared pixel surface (either GPU `IOSurfaceRef` or mmap'd `ShmFd`).
pub enum SharedPixelSurface {
    #[cfg(target_os = "macos")]
    IoSurface {
        ptr: *mut c_void,
        width: u32,
        height: u32,
    },
    Shm {
        fd: RawFd,
        ptr: *mut u8,
        len: usize,
        width: u32,
        height: u32,
    },
}

unsafe impl Send for SharedPixelSurface {}
unsafe impl Sync for SharedPixelSurface {}

impl Drop for SharedPixelSurface {
    fn drop(&mut self) {
        match self {
            #[cfg(target_os = "macos")]
            Self::IoSurface { ptr, .. } => {
                if !ptr.is_null() {
                    unsafe { mac_ffi::CFRelease(*ptr) };
                    *ptr = std::ptr::null_mut();
                }
            }
            Self::Shm { fd, ptr, len, .. } => {
                if !ptr.is_null() && *len > 0 {
                    unsafe { libc::munmap((*ptr).cast(), *len) };
                    *ptr = std::ptr::null_mut();
                }
                if *fd >= 0 {
                    unsafe { libc::close(*fd) };
                    *fd = -1;
                }
            }
        }
    }
}

impl SharedPixelSurface {
    pub fn width(&self) -> u32 {
        match self {
            #[cfg(target_os = "macos")]
            Self::IoSurface { width, .. } => *width,
            Self::Shm { width, .. } => *width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            #[cfg(target_os = "macos")]
            Self::IoSurface { height, .. } => *height,
            Self::Shm { height, .. } => *height,
        }
    }

    pub fn backing_kind(&self) -> SurfaceBackingKind {
        match self {
            #[cfg(target_os = "macos")]
            Self::IoSurface { .. } => SurfaceBackingKind::IoSurfaceMachPort,
            Self::Shm { .. } => SurfaceBackingKind::ShmFd,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn iosurface_raw_ptr(&self) -> Option<*mut c_void> {
        match self {
            Self::IoSurface { ptr, .. } if !ptr.is_null() => Some(*ptr),
            _ => None,
        }
    }

    pub fn shm_raw_fd(&self) -> Option<RawFd> {
        match self {
            Self::Shm { fd, .. } if *fd >= 0 => Some(*fd),
            _ => None,
        }
    }

    pub fn shm_ptr_and_len(&self) -> Option<(*mut u8, usize)> {
        match self {
            Self::Shm { ptr, len, .. } if !ptr.is_null() && *len > 0 => Some((*ptr, *len)),
            _ => None,
        }
    }

    /// Allocate a GPU-backed BGRA8 `IOSurface` on macOS, or fall back to an anonymous unlinked
    /// shared-memory file (`ShmFd`) when `IOSurfaceCreate` is unavailable (e.g. sandboxed CI).
    pub fn allocate(width: u32, height: u32, prefer_iosurface: bool) -> Result<Self> {
        let w = width.max(1);
        let h = height.max(1);
        #[cfg(target_os = "macos")]
        if prefer_iosurface {
            if let Some(surf) = mac_ffi::create_iosurface_bgra(w, h) {
                return Ok(Self::IoSurface {
                    ptr: surf,
                    width: w,
                    height: h,
                });
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = prefer_iosurface;
        Self::allocate_shm(w, h)
    }

    pub fn allocate_shm(width: u32, height: u32) -> Result<Self> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("surface dimensions overflow"))?;
        let dir = std::env::temp_dir();
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let path = dir.join(format!(
            ".snaildock-surf-{}-{}.shm",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let _ = fs::remove_file(&path);
        file.set_len(len as u64)?;
        let fd = file.as_raw_fd();
        std::mem::forget(file);
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        Self::map_shm_fd(fd, width, height)
    }

    pub fn map_shm_fd(fd: RawFd, width: u32, height: u32) -> Result<Self> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("surface dimensions overflow"))?;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            bail!("mmap shared pixel surface failed: {err}");
        }
        Ok(Self::Shm {
            fd,
            ptr: ptr.cast(),
            len,
            width,
            height,
        })
    }

    /// Write BGRA bytes into pixel row 0 (used by tests & software fallback rendering).
    pub fn write_bgra_pixels(&self, bgra: &[u8]) -> Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::IoSurface { ptr, width, height } => {
                mac_ffi::write_iosurface_pixels(*ptr, *width, *height, bgra)
            }
            Self::Shm { ptr, len, .. } => {
                let n = bgra.len().min(*len);
                unsafe { std::ptr::copy_nonoverlapping(bgra.as_ptr(), *ptr, n) };
                Ok(())
            }
        }
    }

    /// Read first `count` bytes of pixel memory (used by tests to verify zero-copy sharing).
    pub fn read_bgra_prefix(&self, count: usize) -> Result<Vec<u8>> {
        match self {
            #[cfg(target_os = "macos")]
            Self::IoSurface { ptr, width, height } => {
                mac_ffi::read_iosurface_prefix(*ptr, *width, *height, count)
            }
            Self::Shm { ptr, len, .. } => {
                let n = count.min(*len);
                let mut out = vec![0u8; n];
                unsafe { std::ptr::copy_nonoverlapping(*ptr, out.as_mut_ptr(), n) };
                Ok(out)
            }
        }
    }

    /// Create a Mach send port right representing this `IOSurface` (caller owns the right).
    #[cfg(target_os = "macos")]
    pub fn create_mach_port(&self) -> Result<u32> {
        match self {
            Self::IoSurface { ptr, .. } => {
                let port = unsafe { mac_ffi::IOSurfaceCreateMachPort(*ptr) };
                ensure!(port != 0, "IOSurfaceCreateMachPort returned MACH_PORT_NULL");
                Ok(port)
            }
            Self::Shm { .. } => bail!("surface is Shm-backed, not IOSurface-backed"),
        }
    }

    /// Import an `IOSurface` in a child process from a received Mach port right.
    #[cfg(target_os = "macos")]
    pub fn from_iosurface_mach_port(mach_port: u32) -> Result<Self> {
        let ptr = unsafe { mac_ffi::IOSurfaceLookupFromMachPort(mach_port) };
        unsafe { mac_ffi::deallocate_port(mach_port) };
        ensure!(
            !ptr.is_null(),
            "IOSurfaceLookupFromMachPort returned null for port {mach_port}"
        );
        let w = unsafe { mac_ffi::IOSurfaceGetWidth(ptr) as u32 };
        let h = unsafe { mac_ffi::IOSurfaceGetHeight(ptr) as u32 };
        Ok(Self::IoSurface {
            ptr,
            width: w,
            height: h,
        })
    }
}

/// Process-wide guard serializing slot-2 `mach_ports_register` during `posix_spawn`
/// so concurrent spawns never clobber each other's rendezvous port.
static RENDEZVOUS_SPAWN_LOCK: Mutex<()> = Mutex::new(());

#[cfg(target_os = "macos")]
pub struct MachRendezvousServer {
    recv_port: u32,
}

#[cfg(target_os = "macos")]
impl MachRendezvousServer {
    pub fn new() -> Result<Self> {
        let recv_port = mac_ffi::allocate_recv_send_port()?;
        Ok(Self { recv_port })
    }

    /// Register `self.recv_port` in `mach_ports_register` slot 2 for the duration of `spawn_fn`,
    /// then immediately restore the original registered ports.
    pub fn with_spawn_inheritance<R>(&self, spawn_fn: impl FnOnce() -> R) -> Result<R> {
        let _guard = RENDEZVOUS_SPAWN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let orig = mac_ffi::lookup_registered_ports();
        mac_ffi::register_slot2_port(self.recv_port, &orig)?;
        let out = spawn_fn();
        let _ = mac_ffi::restore_registered_ports(&orig);
        Ok(out)
    }

    /// Wait for the spawned child to send back its receive-port send right.
    pub fn accept_child_port(&self, timeout_ms: u32) -> Result<(u32, u32)> {
        mac_ffi::recv_port_msg(self.recv_port, timeout_ms)
    }

    /// Send an `IOSurface` Mach port right (created by `IOSurfaceCreateMachPort`) to the child.
    pub fn send_iosurface_port(child_send_port: u32, surf_port: u32, tag: u32) -> Result<()> {
        let res = mac_ffi::send_port_msg(child_send_port, surf_port, tag, 2000);
        unsafe { mac_ffi::deallocate_port(surf_port) };
        res
    }

    pub fn release_send_port(port: u32) {
        if port != 0 {
            unsafe { mac_ffi::deallocate_port(port) };
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MachRendezvousServer {
    fn drop(&mut self) {
        if self.recv_port != 0 {
            unsafe { mac_ffi::destroy_port(self.recv_port) };
            self.recv_port = 0;
        }
    }
}

#[cfg(target_os = "macos")]
pub struct MachRendezvousClient {
    child_recv_port: u32,
}

#[cfg(target_os = "macos")]
impl MachRendezvousClient {
    /// Connect to parent Tier 1 Shell via inherited `mach_ports_register` slot 2.
    pub fn connect_from_inherited(worker_pid: u32) -> Result<Self> {
        let ports = mac_ffi::lookup_registered_ports();
        let parent_port = ports.get(2).copied().unwrap_or(0);
        ensure!(
            parent_port != 0,
            "no inherited Mach rendezvous port in slot 2"
        );
        let child_recv_port = mac_ffi::allocate_recv_send_port()?;
        mac_ffi::send_port_msg(parent_port, child_recv_port, worker_pid, 3000)?;
        Ok(Self { child_recv_port })
    }

    /// Receive an `IOSurface` transferred from Tier 1 Shell, returning `(tag, SharedPixelSurface)`.
    pub fn recv_iosurface(&self, timeout_ms: u32) -> Result<(u32, SharedPixelSurface)> {
        let (port, tag) = mac_ffi::recv_port_msg(self.child_recv_port, timeout_ms)?;
        let surf = SharedPixelSurface::from_iosurface_mach_port(port)?;
        Ok((tag, surf))
    }
}

#[cfg(target_os = "macos")]
impl Drop for MachRendezvousClient {
    fn drop(&mut self) {
        if self.child_recv_port != 0 {
            unsafe { mac_ffi::destroy_port(self.child_recv_port) };
            self.child_recv_port = 0;
        }
    }
}

/// Convert raw FD into owned `File` cleanly (used by callers handling `ShmFd`).
pub unsafe fn raw_fd_to_file(fd: RawFd) -> fs::File {
    fs::File::from_raw_fd(fd)
}

#[cfg(target_os = "macos")]
mod mac_ffi {
    use super::*;

    type MachPortT = u32;
    type KernReturnT = i32;
    const KERN_SUCCESS: KernReturnT = 0;
    const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
    const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
    const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
    const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
    const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
    const MACH_SEND_MSG: u32 = 0x0000_0001;
    const MACH_RCV_MSG: u32 = 0x0000_0002;
    const MACH_SEND_TIMEOUT: u32 = 0x0000_0010;
    const MACH_RCV_TIMEOUT: u32 = 0x0000_0100;
    const K_CF_NUMBER_INT_TYPE: isize = 9;
    const K_IOSURFACE_LOCK_READ_ONLY: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MachMsgHeader {
        msgh_bits: u32,
        msgh_size: u32,
        msgh_remote_port: MachPortT,
        msgh_local_port: MachPortT,
        msgh_voucher_port: MachPortT,
        msgh_id: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MachMsgBody {
        msgh_descriptor_count: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MachMsgPortDescriptor {
        name: MachPortT,
        pad1: u32,
        pad2: u16,
        disposition: u8,
        type_: u8,
    }

    #[repr(C)]
    struct PortSendMsg {
        header: MachMsgHeader,
        body: MachMsgBody,
        port: MachMsgPortDescriptor,
        tag: u32,
    }

    #[link(name = "System")]
    unsafe extern "C" {
        fn mach_task_self() -> MachPortT;
        fn mach_port_allocate(task: MachPortT, right: u32, name: *mut MachPortT) -> KernReturnT;
        fn mach_port_insert_right(
            task: MachPortT,
            name: MachPortT,
            poly: MachPortT,
            poly_poly: u32,
        ) -> KernReturnT;
        fn mach_port_deallocate(task: MachPortT, name: MachPortT) -> KernReturnT;
        fn mach_port_destroy(task: MachPortT, name: MachPortT) -> KernReturnT;
        fn mach_ports_register(
            target_task: MachPortT,
            init_port_set: *const MachPortT,
            init_port_set_cnt: u32,
        ) -> KernReturnT;
        fn mach_ports_lookup(
            target_task: MachPortT,
            init_port_set: *mut *mut MachPortT,
            init_port_set_cnt: *mut u32,
        ) -> KernReturnT;
        fn vm_deallocate(target_task: MachPortT, address: usize, size: usize) -> KernReturnT;
        fn mach_msg(
            msg: *mut MachMsgHeader,
            option: u32,
            send_size: u32,
            rcv_size: u32,
            rcv_name: MachPortT,
            timeout: u32,
            notify: MachPortT,
        ) -> KernReturnT;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub(super) fn CFRelease(cf: *const c_void);
        fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
    }

    #[link(name = "IOSurface", kind = "framework")]
    unsafe extern "C" {
        static kIOSurfaceWidth: *const c_void;
        static kIOSurfaceHeight: *const c_void;
        static kIOSurfaceBytesPerElement: *const c_void;
        static kIOSurfaceBytesPerRow: *const c_void;
        static kIOSurfacePixelFormat: *const c_void;
        fn IOSurfaceCreate(properties: *const c_void) -> *mut c_void;
        pub(super) fn IOSurfaceCreateMachPort(buffer: *mut c_void) -> MachPortT;
        pub(super) fn IOSurfaceLookupFromMachPort(port: MachPortT) -> *mut c_void;
        pub(super) fn IOSurfaceGetWidth(buffer: *mut c_void) -> usize;
        pub(super) fn IOSurfaceGetHeight(buffer: *mut c_void) -> usize;
        fn IOSurfaceGetBytesPerRow(buffer: *mut c_void) -> usize;
        fn IOSurfaceGetBaseAddress(buffer: *mut c_void) -> *mut u8;
        fn IOSurfaceLock(buffer: *mut c_void, options: u32, seed: *mut u32) -> KernReturnT;
        fn IOSurfaceUnlock(buffer: *mut c_void, options: u32, seed: *mut u32) -> KernReturnT;
    }

    pub(super) unsafe fn deallocate_port(port: MachPortT) {
        let _ = mach_port_deallocate(mach_task_self(), port);
    }

    pub(super) unsafe fn destroy_port(port: MachPortT) {
        let _ = mach_port_destroy(mach_task_self(), port);
    }

    pub(super) fn allocate_recv_send_port() -> Result<MachPortT> {
        let mut p: MachPortT = 0;
        let kr = unsafe { mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &mut p) };
        ensure!(kr == KERN_SUCCESS, "mach_port_allocate failed: 0x{kr:x}");
        let kr2 = unsafe {
            mach_port_insert_right(mach_task_self(), p, p, MACH_MSG_TYPE_MAKE_SEND)
        };
        if kr2 != KERN_SUCCESS {
            unsafe { destroy_port(p) };
            bail!("mach_port_insert_right failed: 0x{kr2:x}");
        }
        Ok(p)
    }

    pub(super) fn lookup_registered_ports() -> Vec<MachPortT> {
        let mut ptr: *mut MachPortT = std::ptr::null_mut();
        let mut cnt: u32 = 0;
        let kr = unsafe { mach_ports_lookup(mach_task_self(), &mut ptr, &mut cnt) };
        if kr != KERN_SUCCESS || ptr.is_null() {
            return Vec::new();
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, cnt as usize) };
        let out = slice.to_vec();
        unsafe {
            vm_deallocate(
                mach_task_self(),
                ptr as usize,
                (cnt as usize) * std::mem::size_of::<MachPortT>(),
            );
        }
        out
    }

    pub(super) fn register_slot2_port(port: MachPortT, orig: &[MachPortT]) -> Result<()> {
        let reg = [
            orig.first().copied().unwrap_or(0),
            orig.get(1).copied().unwrap_or(0),
            port,
        ];
        let kr = unsafe { mach_ports_register(mach_task_self(), reg.as_ptr(), 3) };
        ensure!(kr == KERN_SUCCESS, "mach_ports_register failed: 0x{kr:x}");
        Ok(())
    }

    pub(super) fn restore_registered_ports(orig: &[MachPortT]) -> Result<()> {
        let reg = [
            orig.first().copied().unwrap_or(0),
            orig.get(1).copied().unwrap_or(0),
            orig.get(2).copied().unwrap_or(0),
        ];
        let kr = unsafe { mach_ports_register(mach_task_self(), reg.as_ptr(), 3) };
        ensure!(kr == KERN_SUCCESS, "restore mach_ports_register failed: 0x{kr:x}");
        Ok(())
    }

    pub(super) fn send_port_msg(
        remote_port: MachPortT,
        port_to_send: MachPortT,
        tag: u32,
        timeout_ms: u32,
    ) -> Result<()> {
        let mut msg = PortSendMsg {
            header: MachMsgHeader {
                msgh_bits: MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
                msgh_size: std::mem::size_of::<PortSendMsg>() as u32,
                msgh_remote_port: remote_port,
                msgh_local_port: 0,
                msgh_voucher_port: 0,
                msgh_id: 0x4953_0001,
            },
            body: MachMsgBody {
                msgh_descriptor_count: 1,
            },
            port: MachMsgPortDescriptor {
                name: port_to_send,
                pad1: 0,
                pad2: 0,
                disposition: MACH_MSG_TYPE_COPY_SEND as u8,
                type_: MACH_MSG_PORT_DESCRIPTOR,
            },
            tag,
        };
        let kr = unsafe {
            mach_msg(
                &mut msg.header,
                MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                msg.header.msgh_size,
                0,
                0,
                timeout_ms,
                0,
            )
        };
        ensure!(kr == KERN_SUCCESS, "mach_msg send port failed: 0x{kr:x}");
        Ok(())
    }

    pub(super) fn recv_port_msg(recv_port: MachPortT, timeout_ms: u32) -> Result<(MachPortT, u32)> {
        let mut buf = [0u8; 256];
        let kr = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                0,
                buf.len() as u32,
                recv_port,
                timeout_ms,
                0,
            )
        };
        ensure!(kr == KERN_SUCCESS, "mach_msg recv port failed: 0x{kr:x}");
        let msg = unsafe { &*(buf.as_ptr().cast::<PortSendMsg>()) };
        ensure!(
            msg.body.msgh_descriptor_count >= 1 && msg.port.name != 0,
            "mach_msg missing port descriptor"
        );
        Ok((msg.port.name, msg.tag))
    }

    pub(super) fn create_iosurface_bgra(width: u32, height: u32) -> Option<*mut c_void> {
        unsafe {
            let w = width as i32;
            let h = height as i32;
            let bpe = 4i32;
            // Align bytes-per-row to 64 bytes for Metal texture alignment requirements.
            let bpr = ((w * bpe + 63) & !63) as i32;
            let pf = u32::from_be_bytes(*b"BGRA") as i32;
            let keys = [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ];
            let vals = [
                CFNumberCreate(std::ptr::null(), K_CF_NUMBER_INT_TYPE, (&w as *const i32).cast()),
                CFNumberCreate(std::ptr::null(), K_CF_NUMBER_INT_TYPE, (&h as *const i32).cast()),
                CFNumberCreate(std::ptr::null(), K_CF_NUMBER_INT_TYPE, (&bpe as *const i32).cast()),
                CFNumberCreate(std::ptr::null(), K_CF_NUMBER_INT_TYPE, (&bpr as *const i32).cast()),
                CFNumberCreate(std::ptr::null(), K_CF_NUMBER_INT_TYPE, (&pf as *const i32).cast()),
            ];
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                5,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let surf = IOSurfaceCreate(dict);
            CFRelease(dict);
            for v in vals {
                CFRelease(v);
            }
            (!surf.is_null()).then_some(surf)
        }
    }

    pub(super) fn write_iosurface_pixels(
        surf: *mut c_void,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<()> {
        unsafe {
            ensure!(
                IOSurfaceLock(surf, 0, std::ptr::null_mut()) == KERN_SUCCESS,
                "IOSurfaceLock failed"
            );
            let bpr = IOSurfaceGetBytesPerRow(surf);
            let base = IOSurfaceGetBaseAddress(surf);
            let row_bytes = (width as usize) * 4;
            for r in 0..(height as usize) {
                let src_off = r * row_bytes;
                if src_off >= bgra.len() {
                    break;
                }
                let copy_n = row_bytes.min(bgra.len() - src_off).min(bpr);
                std::ptr::copy_nonoverlapping(bgra.as_ptr().add(src_off), base.add(r * bpr), copy_n);
            }
            let _ = IOSurfaceUnlock(surf, 0, std::ptr::null_mut());
        }
        Ok(())
    }

    pub(super) fn read_iosurface_prefix(
        surf: *mut c_void,
        _width: u32,
        _height: u32,
        count: usize,
    ) -> Result<Vec<u8>> {
        let mut out = vec![0u8; count];
        unsafe {
            ensure!(
                IOSurfaceLock(surf, K_IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut())
                    == KERN_SUCCESS,
                "IOSurfaceLock(RO) failed"
            );
            let base = IOSurfaceGetBaseAddress(surf);
            std::ptr::copy_nonoverlapping(base, out.as_mut_ptr(), count);
            let _ = IOSurfaceUnlock(surf, K_IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{recv_fds_with_payload, send_fds_with_payload};
    use std::os::unix::net::UnixStream;

    #[test]
    fn shared_pixel_surface_shm_scm_rights_zero_copy_roundtrip() {
        let s1 = SharedPixelSurface::allocate_shm(128, 128).unwrap();
        s1.write_bgra_pixels(&[0xEF, 0xBE, 0xAD, 0xDE]).unwrap();
        let (tx, rx) = UnixStream::pair().unwrap();
        send_fds_with_payload(&tx, b"surf", &[s1.shm_raw_fd().unwrap()]).unwrap();
        let (_, fds) = recv_fds_with_payload(&rx, 1024).unwrap();
        let s2 = SharedPixelSurface::map_shm_fd(fds[0], 128, 128).unwrap();
        assert_eq!(s2.read_bgra_prefix(4).unwrap(), vec![0xEF, 0xBE, 0xAD, 0xDE]);
        // Mutating through s2 is immediately visible in s1 (same kernel pages).
        s2.write_bgra_pixels(&[0x11, 0x22, 0x33, 0x44]).unwrap();
        assert_eq!(s1.read_bgra_prefix(4).unwrap(), vec![0x11, 0x22, 0x33, 0x44]);
    }
}
