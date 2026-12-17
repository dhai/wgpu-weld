// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

//! The page bridge's other lanes (a spike: what binary messages and shared
//! memory buy against JSON text). The text lane stays as it is
//! (`onyxHost.postMessage(text)`, `post_web_message`); beside it:
//!
//! - **bytes from the page**: `onyxHost.postMessage(arrayBuffer)` arrives
//!   as [`CefSurfaceEvent::WebBinary`](crate::CefSurfaceEvent::WebBinary);
//! - **to the page, as a process message**: [`WebPoster::post_text`] and
//!   [`WebPoster::post_binary`](crate::WebPoster::post_binary): a `message`
//!   event whose `data` is the text, or an `ArrayBuffer`, as
//!   `post_web_message`'s is, without a script compiled for each;
//! - **shared memory** (an OS region the host made: [`SharedRegion`]):
//!   `onyxHost.map(name, size)` maps it in the page's renderer, then
//!   `onyxHost.read(arrayBuffer, offset)` and `onyxHost.write(arrayBuffer,
//!   offset)` copy between it and the page's buffer, with no message. A
//!   sandboxed renderer may not open it (the call throws).
//!
//! Bytes travel in the message's argument list below [`SHARED_FROM`], in a
//! shared memory message (CEF's `CefSharedProcessMessageBuilder`) from it:
//! one copy in, read in place on the other side. V8's memory cage means a
//! page's `ArrayBuffer` cannot wrap memory welding owns: bytes for the page
//! are copied once into a V8 backing store.

/// A page's bytes to the host.
pub(crate) const PAGE_BINARY: &str = "weld.binary";
/// Text to the page, as a process message.
pub(crate) const HOST_TEXT: &str = "weld.post.text";
/// Bytes to the page.
pub(crate) const HOST_BINARY: &str = "weld.post.binary";
/// From this many bytes a binary message goes in shared memory.
pub(crate) const SHARED_FROM: usize = 16 * 1024;
/// A shared memory message's own header: its length, as a `u64`.
const HEADER: usize = 8;

/// The native name of a shared region named `name` (letters, digits, `-`):
/// `/name` on Linux, `Local\name` on Windows.
#[must_use]
pub fn region_name(name: &str) -> String {
    if cfg!(windows) {
        format!("Local\\{name}")
    } else {
        format!("/{name}")
    }
}

/// An OS shared memory region the host makes and a page maps by name
/// (`onyxHost.map`): read and written by both, no message between. Gone
/// (unlinked, unmapped) when dropped; a page that mapped it keeps its
/// mapping until its renderer goes.
#[derive(Debug)]
pub struct SharedRegion {
    name: String,
    ptr: *mut u8,
    size: usize,
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

// SAFETY: the region is plain memory mapped for the process; whoever holds
// it decides who reads and writes it, as with any shared memory.
unsafe impl Send for SharedRegion {}

impl SharedRegion {
    /// A new region of `size` bytes named `name` (see [`region_name`]), zeroed.
    ///
    /// # Errors
    /// The OS's: a name taken, no memory; not on macOS yet.
    pub fn create(name: &str, size: usize) -> Result<Self, crate::WeldError> {
        let err = |what: &str| crate::WeldError::BrowserOp(format!("shared region {name}: {what}"));
        let native = region_name(name);
        #[cfg(target_os = "linux")]
        {
            let cname = std::ffi::CString::new(native).map_err(|_| err("a NUL in the name"))?;
            // SAFETY: plain libc calls on a name and a descriptor this block owns
            unsafe {
                let fd = libc::shm_open(
                    cname.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                    0o600,
                );
                if fd < 0 {
                    return Err(err(&std::io::Error::last_os_error().to_string()));
                }
                let len = libc::off_t::try_from(size).map_err(|_| err("too large"))?;
                if libc::ftruncate(fd, len) != 0 {
                    let e = std::io::Error::last_os_error();
                    libc::close(fd);
                    libc::shm_unlink(cname.as_ptr());
                    return Err(err(&e.to_string()));
                }
                let ptr = libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                libc::close(fd);
                if ptr == libc::MAP_FAILED {
                    let e = std::io::Error::last_os_error();
                    libc::shm_unlink(cname.as_ptr());
                    return Err(err(&e.to_string()));
                }
                Ok(SharedRegion {
                    name: name.to_owned(),
                    ptr: ptr.cast(),
                    size,
                })
            }
        }
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
            use windows::Win32::System::Memory::{
                CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
            };
            let wide: Vec<u16> = native.encode_utf16().chain(Some(0)).collect();
            let size64 = size as u64;
            // SAFETY: a pagefile-backed mapping this block owns; the name outlives the call
            unsafe {
                let handle = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    (size64 >> 32) as u32,
                    size64 as u32,
                    windows::core::PCWSTR(wide.as_ptr()),
                )
                .map_err(|e| err(&e.to_string()))?;
                let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size);
                if view.Value.is_null() {
                    let e = std::io::Error::last_os_error();
                    let _ = windows::Win32::Foundation::CloseHandle(handle);
                    return Err(err(&e.to_string()));
                }
                Ok(SharedRegion {
                    name: name.to_owned(),
                    ptr: view.Value.cast(),
                    size,
                    handle,
                })
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (native, size);
            Err(err("not on this platform yet"))
        }
    }

    /// Its name, as `onyxHost.map` takes it.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Its bytes. Another process may write them meanwhile: what it means
    /// is the reader's protocol (a sequence count, a lock).
    #[must_use]
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.ptr
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.size
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }
}

impl Drop for SharedRegion {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        // SAFETY: the mapping and the name are this region's own
        unsafe {
            libc::munmap(self.ptr.cast(), self.size);
            if let Ok(cname) = std::ffi::CString::new(region_name(&self.name)) {
                libc::shm_unlink(cname.as_ptr());
            }
        }
        #[cfg(windows)]
        // SAFETY: the view and the handle are this region's own
        unsafe {
            use windows::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast(),
            });
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(feature = "cef-runtime")]
pub(crate) mod cef_backed {
    use super::{HEADER, SHARED_FROM};
    use cef::*;
    use std::cell::RefCell;

    /// A message named `name` carrying `bytes`: in its argument list below
    /// `SHARED_FROM`, else in shared memory (its length first).
    pub(crate) fn binary_message(name: &str, bytes: &[u8]) -> Option<ProcessMessage> {
        let cname: CefString = name.into();
        if bytes.len() >= SHARED_FROM {
            let builder =
                shared_process_message_builder_create(Some(&cname), bytes.len() + HEADER)?;
            if builder.is_valid() == 0 || builder.size() < bytes.len() + HEADER {
                return None;
            }
            // SAFETY: the builder's memory is `size()` writable bytes until `build`
            unsafe {
                let to = builder.memory().cast::<u8>();
                std::ptr::copy_nonoverlapping(
                    (bytes.len() as u64).to_le_bytes().as_ptr(),
                    to,
                    HEADER,
                );
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), to.add(HEADER), bytes.len());
            }
            return builder.build();
        }
        let message = process_message_create(Some(&cname))?;
        if !bytes.is_empty() {
            let list = message.argument_list()?;
            let mut value = binary_value_create(Some(bytes))?;
            list.set_binary(0, Some(&mut value));
        }
        Some(message)
    }

    /// `f` on a binary message's bytes, read in place (no copy).
    pub(crate) fn with_bytes<R>(message: &ProcessMessage, f: impl FnOnce(&[u8]) -> R) -> R {
        if let Some(region) = message
            .shared_memory_region()
            .filter(|r| r.is_valid() != 0 && r.size() >= HEADER)
        {
            // SAFETY: the region is `size()` readable bytes while it lives;
            // the length written first is checked against it
            let bytes = unsafe {
                let from = region.memory().cast::<u8>().cast_const();
                let mut len = [0u8; HEADER];
                std::ptr::copy_nonoverlapping(from, len.as_mut_ptr(), HEADER);
                let len = usize::try_from(u64::from_le_bytes(len))
                    .unwrap_or(usize::MAX)
                    .min(region.size() - HEADER);
                std::slice::from_raw_parts(from.add(HEADER), len)
            };
            return f(bytes);
        }
        let value = message
            .argument_list()
            .filter(|l| l.size() > 0)
            .and_then(|l| l.binary(0));
        match value {
            Some(value) if value.size() > 0 => {
                // SAFETY: the value's `size()` bytes while it lives
                let bytes = unsafe {
                    std::slice::from_raw_parts(value.raw_data().cast::<u8>(), value.size())
                };
                f(bytes)
            },
            _ => f(&[]),
        }
    }

    /// An `ArrayBuffer`'s bytes, where V8 keeps them (the page's, valid
    /// during the call), and their length; null for an empty one.
    fn buffer_raw(value: &V8Value) -> Option<(*mut u8, usize)> {
        if value.is_array_buffer() == 0 {
            return None;
        }
        let len = value.array_buffer_byte_length();
        let data = value.array_buffer_data().cast::<u8>();
        Some(if data.is_null() {
            (std::ptr::null_mut(), 0)
        } else {
            (data, len)
        })
    }

    /// A page's bytes as an `ArrayBuffer`: copied once into V8's cage. In
    /// an entered context.
    pub(crate) fn array_buffer(bytes: &[u8]) -> Option<V8Value> {
        let mut store = v8_backing_store_create(bytes.len())?;
        if !bytes.is_empty() {
            // SAFETY: a new store of `bytes.len()` writable bytes
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    store.data().cast::<u8>(),
                    bytes.len(),
                )
            };
        }
        v8_value_create_array_buffer_from_backing_store(Some(&mut store))
    }

    /// A region this renderer mapped (`onyxHost.map`): one a page.
    struct Mapped {
        ptr: *mut u8,
        size: usize,
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            #[cfg(target_os = "linux")]
            // SAFETY: the mapping is this one's own
            unsafe {
                libc::munmap(self.ptr.cast(), self.size);
            }
            #[cfg(windows)]
            // SAFETY: the view is this one's own
            unsafe {
                use windows::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr.cast(),
                });
            }
        }
    }

    thread_local! {
        // the renderer's main thread runs every page's script
        static MAPPED: RefCell<Option<Mapped>> = const { RefCell::new(None) };
    }

    fn map(name: &str, size: usize) -> Result<Mapped, String> {
        let native = super::region_name(name);
        #[cfg(target_os = "linux")]
        {
            let cname =
                std::ffi::CString::new(native).map_err(|_| "a NUL in the name".to_owned())?;
            // SAFETY: plain libc calls on a descriptor this block owns
            unsafe {
                let fd = libc::shm_open(cname.as_ptr(), libc::O_RDWR, 0);
                if fd < 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                // Chromium's sandbox refuses the open (EPERM, seen 2026-12-17);
                // a region smaller than asked is someone else's: refuse it too
                let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
                let found = if libc::fstat(fd, stat.as_mut_ptr()) == 0 {
                    stat.assume_init().st_size
                } else {
                    -1
                };
                if usize::try_from(found).map_or(true, |found| found < size) {
                    libc::close(fd);
                    return Err(format!(
                        "not the host's region ({found} bytes, not {size}: a sandboxed renderer?)"
                    ));
                }
                let ptr = libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                libc::close(fd);
                if ptr == libc::MAP_FAILED {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                Ok(Mapped {
                    ptr: ptr.cast(),
                    size,
                })
            }
        }
        #[cfg(windows)]
        {
            use windows::Win32::System::Memory::{
                FILE_MAP_ALL_ACCESS, MapViewOfFile, OpenFileMappingW,
            };
            let wide: Vec<u16> = native.encode_utf16().chain(Some(0)).collect();
            // SAFETY: a named mapping opened and viewed; the handle closed
            // once viewed (the view keeps the mapping)
            unsafe {
                let handle = OpenFileMappingW(
                    FILE_MAP_ALL_ACCESS.0,
                    false,
                    windows::core::PCWSTR(wide.as_ptr()),
                )
                .map_err(|e| e.to_string())?;
                let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size);
                let _ = windows::Win32::Foundation::CloseHandle(handle);
                if view.Value.is_null() {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                Ok(Mapped {
                    ptr: view.Value.cast(),
                    size,
                })
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (native, size);
            Err("not on this platform yet".to_owned())
        }
    }

    fn number(value: Option<&V8Value>) -> Option<f64> {
        let v = value?;
        if v.is_int() != 0 || v.is_uint() != 0 || v.is_double() != 0 {
            Some(v.double_value())
        } else {
            None
        }
    }

    // The region is the mapping's (`MAPPED`): V8 lets go, nothing to free.
    wrap_v8_array_buffer_release_callback! {
        struct KeepMapping;

        impl V8ArrayBufferReleaseCallback {
            fn release_buffer(&self, _buffer: *mut u8) {}
        }
    }

    /// The SharedArrayBuffer probe (browsers.md §5.3): `kind(value)`, what
    /// CEF makes of a value; `view()`, an `ArrayBuffer` over the mapped
    /// region itself, no copy (CEF's header: null under V8's sandbox).
    pub(crate) fn probe(name: &str, args: &[Option<V8Value>]) -> Option<Result<V8Value, String>> {
        let arg = |i: usize| args.get(i).and_then(Option::as_ref);
        match name {
            "kind" => {
                let text = arg(0).map_or_else(
                    || "no argument".to_owned(),
                    |v| {
                        let buffer = v.is_array_buffer() != 0;
                        format!(
                            "object {} array_buffer {} byte_length {} data {}",
                            v.is_object() != 0,
                            buffer,
                            if buffer {
                                v.array_buffer_byte_length()
                            } else {
                                0
                            },
                            buffer && !v.array_buffer_data().is_null(),
                        )
                    },
                );
                Some(
                    v8_value_create_string(Some(&text.as_str().into()))
                        .ok_or_else(|| "no string".to_owned()),
                )
            },
            "view" => Some(MAPPED.with(|m| {
                let m = m.borrow();
                let mapped = m.as_ref().ok_or("nothing mapped")?;
                let mut keep = KeepMapping::new();
                v8_value_create_array_buffer(mapped.ptr, mapped.size, Some(&mut keep)).ok_or_else(
                    || "CreateArrayBuffer over the region gave null (V8's sandbox)".to_owned(),
                )
            })),
            _ => None,
        }
    }

    /// `onyxHost.map(name, size)`, `read(buffer, offset)`, `write(buffer,
    /// offset)`: the bytes copied, or what went wrong.
    pub(crate) fn shared(name: &str, args: &[Option<V8Value>]) -> Result<f64, String> {
        let arg = |i: usize| args.get(i).and_then(Option::as_ref);
        match name {
            "map" => {
                let region = arg(0)
                    .filter(|v| v.is_string() != 0)
                    .map(|v| CefString::from(&v.string_value()).to_string());
                let (Some(region), Some(size)) = (region, number(arg(1))) else {
                    return Err("map takes a name and a size".into());
                };
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a size from the page, checked > 0"
                )]
                let size = size as usize;
                if size == 0 {
                    return Err("map: size 0".into());
                }
                let mapped = map(&region, size).map_err(|e| format!("map {region}: {e}"))?;
                MAPPED.with(|m| *m.borrow_mut() = Some(mapped));
                #[expect(clippy::cast_precision_loss, reason = "a region's size")]
                Ok(size as f64)
            },
            "read" | "write" => {
                let (buffer, len) = arg(0)
                    .and_then(buffer_raw)
                    .ok_or_else(|| format!("{name} takes an ArrayBuffer"))?;
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "an offset from the page, clamped"
                )]
                let offset = number(arg(1)).unwrap_or(0.0).max(0.0) as usize;
                MAPPED.with(|m| {
                    let m = m.borrow();
                    let mapped = m.as_ref().ok_or("nothing mapped")?;
                    let n = len.min(mapped.size.saturating_sub(offset));
                    if n == 0 {
                        return Ok(0.0);
                    }
                    // SAFETY: `n` bytes inside both the mapping and the buffer
                    unsafe {
                        let region = mapped.ptr.add(offset);
                        if name == "read" {
                            std::ptr::copy_nonoverlapping(region, buffer, n);
                        } else {
                            std::ptr::copy_nonoverlapping(buffer, region, n);
                        }
                    }
                    #[expect(clippy::cast_precision_loss, reason = "a count of bytes")]
                    Ok(n as f64)
                })
            },
            _ => Err(format!("no {name}")),
        }
    }

    /// The page's bytes (`postMessage(arrayBuffer)`) as a message to the host.
    pub(crate) fn page_bytes(value: &V8Value) -> Option<ProcessMessage> {
        let (data, len) = buffer_raw(value)?;
        let bytes = if data.is_null() {
            &[][..]
        } else {
            // SAFETY: the buffer's `len` bytes, alive during the page's call
            unsafe { std::slice::from_raw_parts(data, len) }
        };
        binary_message(super::PAGE_BINARY, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_region_is_named_as_its_platform_names_them() {
        let name = region_name("onyx-1");
        assert!(name == "/onyx-1" || name == "Local\\onyx-1");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_region_is_made_zeroed_and_gone_when_dropped() {
        let name = format!("weld-test-{}", std::process::id());
        let region = SharedRegion::create(&name, 4096).unwrap();
        // SAFETY: the region's own 4096 bytes
        let bytes = unsafe { std::slice::from_raw_parts_mut(region.as_mut_ptr(), region.len()) };
        assert!(bytes.iter().all(|b| *b == 0));
        bytes[0] = 7;
        assert!(
            SharedRegion::create(&name, 4096).is_err(),
            "the name is taken"
        );
        drop(region);
        assert!(
            SharedRegion::create(&name, 4096).is_ok(),
            "unlinked when dropped"
        );
    }
}
