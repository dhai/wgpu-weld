// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

//! The page bridge's other lanes, beside its text one
//! (`onyxHost.postMessage(text)`, `post_web_message`):
//!
//! - **bytes from the page**: `onyxHost.postMessage(arrayBuffer)` arrives
//!   as [`CefSurfaceEvent::WebBinary`](crate::CefSurfaceEvent::WebBinary);
//! - **to the page, as a process message**: [`WebPoster::post_text`] and
//!   [`WebPoster::post_binary`](crate::WebPoster::post_binary): a `message`
//!   event whose `data` is the text, or an `ArrayBuffer`, as
//!   `post_web_message`'s is, without a script compiled for each.
//!
//! Bytes travel in the message's argument list below [`SHARED_FROM`], in a
//! shared memory message (CEF's `CefSharedProcessMessageBuilder`) from it:
//! one copy in, read in place on the other side. V8's memory cage means a
//! page's `ArrayBuffer` cannot wrap memory welding owns: bytes for the page
//! are copied once into a V8 backing store. (A region shared for a page's
//! lifetime was tried and dropped, 2026-12-17: a sandboxed renderer may not
//! open one, and V8's sandbox lets JS reach one only through a copy, so it
//! bought a message's cost and no more; nor can a `SharedArrayBuffer`
//! cross: CEF sees one as a plain object.)
//!
//! [`WebPoster::post_text`]: crate::WebPoster::post_text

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

#[cfg(feature = "cef-runtime")]
pub(crate) mod cef_backed {
    use super::{HEADER, SHARED_FROM};
    use cef::*;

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
