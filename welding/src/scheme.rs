// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

//! Custom schemes served by the host, and the page-to-host message sender.
//!
//! Both are process-wide and must be set **in every process** before
//! [`CefRuntime::execute_process_from`](crate::CefRuntime::execute_process_from):
//! CEF asks each process (browser, renderer, utility) for its schemes when
//! it starts, and a scheme registered in one process and not another does
//! not work. A host that re-executes its own binary calls these at the top of
//! `main`, before the subprocess check:
//!
//! ```no_run
//! welding::register_custom_schemes(vec![welding::CustomScheme::standard_secure("app")]).unwrap();
//! welding::set_page_bridge("weld").unwrap();
//! ```
//!
//! Then, in the browser process once the runtime is up, each scheme gets a
//! handler ([`CefRuntime::register_scheme_handler`](crate::CefRuntime::register_scheme_handler)):
//! a function from a request to a response, headers included (so a page can
//! be served with COOP / COEP / CSP).
//!
//! The page bridge installs `window.<name>.postMessage(text)` in each main
//! frame; its messages arrive as [`CefSurfaceEvent::WebMessage`](crate::CefSurfaceEvent::WebMessage).
//! The other way is [`post_web_message`](crate::CefSurface::post_web_message).

use std::sync::{Arc, OnceLock};

use crate::error::WeldError;

/// A scheme CEF is told about at start-up. The flags are CEF's
/// `cef_scheme_options_t`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomScheme {
    /// lower case, as URLs write it (`app`)
    pub name: String,
    /// `scheme://host/path`: origins, relative URLs, cookies
    pub standard: bool,
    /// only loaded by pages of its own scheme or `file:`
    pub local: bool,
    /// only shown by pages of its own scheme
    pub display_isolated: bool,
    /// a secure context, as HTTPS (needed for `crossOriginIsolated`)
    pub secure: bool,
    /// CORS requests allowed to it
    pub cors_enabled: bool,
    /// CSP checks skipped for it
    pub csp_bypassing: bool,
    /// `fetch()` allowed to it
    pub fetch_enabled: bool,
}

impl CustomScheme {
    /// A scheme a page is served from as if it were HTTPS: standard, secure,
    /// CORS and fetch enabled.
    #[must_use]
    pub fn standard_secure(name: &str) -> Self {
        CustomScheme {
            name: name.to_ascii_lowercase(),
            standard: true,
            local: false,
            display_isolated: false,
            secure: true,
            cors_enabled: true,
            csp_bypassing: false,
            fetch_enabled: true,
        }
    }

    /// CEF's option bits.
    #[must_use]
    pub fn options(&self) -> i32 {
        // cef_scheme_options_t
        let flags = [
            (self.standard, 1 << 0),
            (self.local, 1 << 1),
            (self.display_isolated, 1 << 2),
            (self.secure, 1 << 3),
            (self.cors_enabled, 1 << 4),
            (self.csp_bypassing, 1 << 5),
            (self.fetch_enabled, 1 << 6),
        ];
        flags
            .iter()
            .filter(|(on, _)| *on)
            .fold(0, |bits, (_, bit)| bits | bit)
    }
}

static SCHEMES: OnceLock<Vec<CustomScheme>> = OnceLock::new();
static BRIDGE: OnceLock<String> = OnceLock::new();

/// The schemes every process registers. Once per process, before
/// `execute_process_from`.
///
/// # Errors
/// Called twice, or a name that is not a scheme (`[a-z][a-z0-9+.-]*`).
pub fn register_custom_schemes(schemes: Vec<CustomScheme>) -> Result<(), WeldError> {
    for s in &schemes {
        let mut chars = s.name.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c));
        if !valid {
            return Err(WeldError::BrowserOp(format!(
                "'{}' is not a scheme name",
                s.name
            )));
        }
    }
    SCHEMES
        .set(schemes)
        .map_err(|_| WeldError::BrowserOp("custom schemes are already registered".into()))
}

/// The schemes registered in this process.
#[must_use]
pub fn custom_schemes() -> &'static [CustomScheme] {
    SCHEMES.get().map_or(&[], Vec::as_slice)
}

/// Install `window.<name>.postMessage(text)` in each main frame. Once per
/// process, before `execute_process_from`.
///
/// # Errors
/// Called twice, or a name that is not a JavaScript identifier.
pub fn set_page_bridge(name: &str) -> Result<(), WeldError> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if !valid {
        return Err(WeldError::BrowserOp(format!(
            "'{name}' is not an identifier"
        )));
    }
    BRIDGE
        .set(name.to_owned())
        .map_err(|_| WeldError::BrowserOp("the page bridge is already set".into()))
}

/// The page bridge's name in this process, if set.
#[must_use]
pub fn page_bridge() -> Option<&'static str> {
    BRIDGE.get().map(String::as_str)
}

/// A request to a custom scheme, as the handler sees it.
#[derive(Clone, Debug)]
pub struct SchemeRequest {
    pub url: String,
    pub method: String,
}

/// What a scheme handler answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemeResponse {
    pub status: u16,
    pub mime: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl SchemeResponse {
    /// 200 with `body` as `mime`.
    #[must_use]
    pub fn ok(mime: &str, body: Vec<u8>) -> Self {
        SchemeResponse {
            status: 200,
            mime: mime.to_owned(),
            headers: Vec::new(),
            body,
        }
    }

    /// An error status with a plain-text reason.
    #[must_use]
    pub fn error(status: u16, reason: &str) -> Self {
        SchemeResponse {
            status,
            mime: "text/plain".to_owned(),
            headers: Vec::new(),
            body: reason.as_bytes().to_vec(),
        }
    }

    /// One more header.
    #[must_use]
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

/// A scheme's handler: called on CEF's IO thread, once per request.
pub type SchemeHandler = Arc<dyn Fn(&SchemeRequest) -> SchemeResponse + Send + Sync>;

#[cfg(feature = "cef-runtime")]
pub(crate) mod cef_backed {
    use std::sync::Mutex;

    use cef::*;

    use super::{SchemeHandler, SchemeRequest, SchemeResponse};

    /// The schemes, added to CEF's registrar (every process).
    pub(crate) fn add_to(registrar: &mut cef::SchemeRegistrar) {
        for scheme in super::custom_schemes() {
            let name: cef::CefString = scheme.name.as_str().into();
            registrar.add_custom_scheme(Some(&name), scheme.options());
        }
    }

    /// A response being read: what is left of it.
    struct Served {
        response: SchemeResponse,
        offset: usize,
    }

    wrap_resource_handler! {
        struct WeldResourceHandler {
            handler: SchemeHandler,
            served: std::sync::Arc<Mutex<Option<Served>>>,
        }

        impl ResourceHandler {
            fn open(
                &self,
                request: Option<&mut cef::Request>,
                handle_request: Option<&mut ::std::os::raw::c_int>,
                _callback: Option<&mut cef::Callback>,
            ) -> ::std::os::raw::c_int {
                crate::callback_boundary(|| {
                    let Some(request) = request else { return 0 };
                    let asked = SchemeRequest {
                        url: cef::CefString::from(&request.url()).to_string(),
                        method: cef::CefString::from(&request.method()).to_string(),
                    };
                    let response = (self.handler)(&asked);
                    *crate::callback_lock(&self.served) = Some(Served { response, offset: 0 });
                    if let Some(handle) = handle_request {
                        *handle = 1;
                    }
                    1
                })
            }

            fn response_headers(
                &self,
                response: Option<&mut cef::Response>,
                response_length: Option<&mut i64>,
                _redirect_url: Option<&mut cef::CefString>,
            ) {
                crate::callback_boundary(|| {
                    let served = crate::callback_lock(&self.served);
                    let (Some(served), Some(response)) = (served.as_ref(), response) else { return };
                    let r = &served.response;
                    response.set_status(i32::from(r.status));
                    let mime: cef::CefString = r.mime.as_str().into();
                    response.set_mime_type(Some(&mime));
                    for (name, value) in &r.headers {
                        let (name, value): (cef::CefString, cef::CefString) = (name.as_str().into(), value.as_str().into());
                        response.set_header_by_name(Some(&name), Some(&value), 1);
                    }
                    if let Some(length) = response_length {
                        *length = i64::try_from(r.body.len()).unwrap_or(-1);
                    }
                })
            }

            fn skip(
                &self,
                bytes_to_skip: i64,
                bytes_skipped: Option<&mut i64>,
                _callback: Option<&mut cef::ResourceSkipCallback>,
            ) -> ::std::os::raw::c_int {
                crate::callback_boundary(|| {
                    let mut served = crate::callback_lock(&self.served);
                    let Some(s) = served.as_mut() else { return 0 };
                    let left = s.response.body.len() - s.offset;
                    let n = usize::try_from(bytes_to_skip.max(0)).unwrap_or(0).min(left);
                    s.offset += n;
                    if let Some(skipped) = bytes_skipped {
                        *skipped = i64::try_from(n).unwrap_or(0);
                    }
                    i32::from(n > 0)
                })
            }

            fn read(
                &self,
                data_out: *mut u8,
                bytes_to_read: ::std::os::raw::c_int,
                bytes_read: Option<&mut ::std::os::raw::c_int>,
                _callback: Option<&mut cef::ResourceReadCallback>,
            ) -> ::std::os::raw::c_int {
                crate::callback_boundary(|| {
                    let mut served = crate::callback_lock(&self.served);
                    let Some(s) = served.as_mut() else { return 0 };
                    let left = &s.response.body[s.offset..];
                    let n = usize::try_from(bytes_to_read.max(0)).unwrap_or(0).min(left.len());
                    if n == 0 || data_out.is_null() {
                        if let Some(read) = bytes_read {
                            *read = 0;
                        }
                        return 0;
                    }
                    // SAFETY: CEF hands a buffer of `bytes_to_read` bytes; `n` is no more.
                    unsafe { std::ptr::copy_nonoverlapping(left.as_ptr(), data_out, n) };
                    s.offset += n;
                    if let Some(read) = bytes_read {
                        *read = i32::try_from(n).unwrap_or(0);
                    }
                    1
                })
            }

            fn cancel(&self) {
                crate::callback_boundary(|| {
                    crate::callback_lock(&self.served).take();
                });
            }
        }
    }

    wrap_scheme_handler_factory! {
        pub(crate) struct WeldSchemeHandlerFactory {
            handler: SchemeHandler,
        }

        impl SchemeHandlerFactory {
            fn create(
                &self,
                _browser: Option<&mut cef::Browser>,
                _frame: Option<&mut cef::Frame>,
                _scheme_name: Option<&cef::CefString>,
                _request: Option<&mut cef::Request>,
            ) -> Option<cef::ResourceHandler> {
                crate::callback_boundary(|| {
                    Some(WeldResourceHandler::new(self.handler.clone(), std::sync::Arc::new(Mutex::new(None))))
                })
            }
        }
    }

    /// The handlers registered so far: each producer's request context gets
    /// them too (profile.rs), since a global factory only serves the global
    /// context and every producer has its own.
    static HANDLERS: Mutex<Vec<(String, Option<String>, SchemeHandler)>> = Mutex::new(Vec::new());

    /// The handler for `scheme` (and `domain`, if given) in this process:
    /// the global context now, and every producer's context made after.
    pub(crate) fn register(scheme: &str, domain: Option<&str>, handler: SchemeHandler) -> bool {
        crate::callback_lock(&HANDLERS).push((
            scheme.to_owned(),
            domain.map(str::to_owned),
            handler.clone(),
        ));
        let scheme: cef::CefString = scheme.into();
        let domain: Option<cef::CefString> = domain.map(Into::into);
        let mut factory = WeldSchemeHandlerFactory::new(handler);
        cef::register_scheme_handler_factory(Some(&scheme), domain.as_ref(), Some(&mut factory))
            != 0
    }

    /// Every handler registered, on a producer's own request context.
    pub(crate) fn register_on(context: &cef::RequestContext) {
        for (scheme, domain, handler) in crate::callback_lock(&HANDLERS).iter() {
            let scheme: cef::CefString = scheme.as_str().into();
            let domain: Option<cef::CefString> = domain.as_deref().map(Into::into);
            let mut factory = WeldSchemeHandlerFactory::new(handler.clone());
            context.register_scheme_handler_factory(
                Some(&scheme),
                domain.as_ref(),
                Some(&mut factory),
            );
        }
    }
}

#[cfg(feature = "cef-runtime")]
impl crate::CefRuntime {
    /// Serve `scheme` (one of [`register_custom_schemes`]', or a built-in
    /// such as `https` with a `domain`) with `handler`, in this (the
    /// browser) process, once the runtime is initialized.
    ///
    /// # Errors
    /// CEF refused the registration.
    pub fn register_scheme_handler(
        &self,
        scheme: &str,
        domain: Option<&str>,
        handler: SchemeHandler,
    ) -> Result<(), WeldError> {
        if cef_backed::register(scheme, domain, handler) {
            Ok(())
        } else {
            Err(WeldError::BrowserOp(format!(
                "CEF refused a handler for {scheme}:"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standard_secure_scheme_sets_its_bits() {
        let s = CustomScheme::standard_secure("App");
        assert_eq!(s.name, "app");
        assert_eq!(s.options(), 1 | 8 | 16 | 64);
    }

    #[test]
    fn responses_carry_their_headers() {
        let r = SchemeResponse::ok("text/html", b"<p>".to_vec())
            .with_header("Cross-Origin-Opener-Policy", "same-origin");
        assert_eq!(r.status, 200);
        assert_eq!(
            r.headers,
            vec![(
                "Cross-Origin-Opener-Policy".to_owned(),
                "same-origin".to_owned()
            )]
        );
        assert_eq!(SchemeResponse::error(404, "no").status, 404);
    }
}
