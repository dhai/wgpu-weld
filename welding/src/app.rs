// Copyright 2026 Mark Alan Boykin
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

//! welding's `CefApp`: the renderer-side half of the runtime.
//!
//! CEF splits work across processes, and a `CefApp` is the only hook that
//! exists in *both*. Without one, a host is confined to what the browser
//! process can answer on its own, which is why script results were previously
//! impossible rather than merely unwired: JavaScript evaluates in the renderer,
//! and nothing was listening there.
//!
//! The app is constructed identically in the browser process (passed to
//! `cef_initialize`) and in every subprocess (passed to `cef_execute_process`),
//! because CEF hands the same object to both roles and takes the handlers each
//! one needs.

use std::sync::{Arc, Mutex};

use crate::{
    error::WeldError,
    surface::{CefSurfaceEvent, WebEventQueue, WebRequestId},
};

/// Accepted script requests that have not settled yet.
#[derive(Debug)]
pub(crate) struct PendingScripts {
    ids: Mutex<Vec<WebRequestId>>,
    events: Arc<WebEventQueue>,
}

impl PendingScripts {
    pub(crate) fn new(events: Arc<WebEventQueue>) -> Self {
        Self {
            ids: Mutex::new(Vec::new()),
            events,
        }
    }

    pub(crate) fn begin(&self, id: WebRequestId) -> Result<(), WeldError> {
        let mut ids = crate::callback_lock(&self.ids);
        if ids.contains(&id) {
            return Err(WeldError::BrowserOp(
                "that script request id is already in flight".into(),
            ));
        }
        ids.push(id);
        Ok(())
    }

    /// Retract a request when a platform reports synchronous send refusal.
    /// Windows' cef-rs binding exposes this send as unit, while Linux and
    /// macOS preserve CEF's integer acceptance result.
    #[allow(dead_code)]
    pub(crate) fn abort(&self, id: WebRequestId) {
        let mut ids = crate::callback_lock(&self.ids);
        if let Some(index) = ids.iter().position(|pending| *pending == id) {
            ids.remove(index);
        }
    }

    pub(crate) fn complete(&self, id: WebRequestId, result: Result<String, String>) {
        let accepted = {
            let mut ids = crate::callback_lock(&self.ids);
            ids.iter()
                .position(|pending| *pending == id)
                .map(|index| ids.remove(index))
                .is_some()
        };
        if accepted {
            self.events
                .push(CefSurfaceEvent::ScriptCompleted { id, result });
        }
    }

    pub(crate) fn fail_all(&self, reason: &str) {
        let ids = std::mem::take(&mut *crate::callback_lock(&self.ids));
        for id in ids {
            self.events.push(CefSurfaceEvent::ScriptCompleted {
                id,
                result: Err(reason.to_owned()),
            });
        }
    }
}

/// Message names on the browser/renderer channel.
pub(crate) const EVAL_REQUEST: &str = "weld.eval";
pub(crate) const EVAL_RESULT: &str = "weld.eval.result";
/// A page's message to the host (the page bridge, scheme.rs).
pub(crate) const PAGE_MESSAGE: &str = "weld.message";

/// Wrap the caller's script so the renderer always returns a JSON string.
///
/// The indirection through a function keeps a bare expression working (`2+2`)
/// alongside statements, and `JSON.stringify(undefined)` is itself `undefined`
/// rather than a string, so that case is normalised to JSON `null`.
pub(crate) fn wrap_script(script: &str) -> String {
    format!(
        "(function() {{ var __weld = (function() {{ return ({script}); }})(); \
         return __weld === undefined ? \"null\" : JSON.stringify(__weld); }})()"
    )
}

#[cfg(feature = "cef-runtime")]
mod cef_backed {
    use super::{EVAL_REQUEST, EVAL_RESULT};
    use cef::*;
    use std::sync::Arc;

    // The page bridge's `postMessage(text)`: the text to the browser
    // process as `weld.message` (a `WebMessage` event there); an
    // `ArrayBuffer`, as `weld.binary` (`WebBinary`: bridge.rs). Its
    // `map`, `read`, `write`: the shared region (bridge.rs).
    cef::wrap_v8_handler! {
        pub(crate) struct WeldBridgeHandler {}

        impl V8Handler {
            fn execute(
                &self,
                name: Option<&cef::CefString>,
                _object: Option<&mut cef::V8Value>,
                arguments: Option<&[Option<cef::V8Value>]>,
                retval: Option<&mut Option<cef::V8Value>>,
                exception: Option<&mut cef::CefString>,
            ) -> ::std::os::raw::c_int {
                crate::callback_boundary(|| {
                    let name = name.map(|n| n.to_string()).unwrap_or_default();
                    if let Some(probed) = crate::bridge::cef_backed::probe(&name, arguments.unwrap_or_default()) {
                        match probed {
                            Ok(value) => {
                                if let Some(retval) = retval {
                                    *retval = Some(value);
                                }
                            }
                            Err(e) => {
                                if let Some(x) = exception {
                                    x.try_set(&e);
                                }
                            }
                        }
                        return 1;
                    }
                    if name != "postMessage" {
                        match crate::bridge::cef_backed::shared(&name, arguments.unwrap_or_default()) {
                            Ok(n) => {
                                if let Some(retval) = retval {
                                    *retval = cef::v8_value_create_double(n);
                                }
                            }
                            Err(e) => {
                                // in place: cef-rs does not copy a new string back
                                if let Some(x) = exception {
                                    x.try_set(&e);
                                }
                            }
                        }
                        return 1;
                    }
                    let first = arguments.and_then(|a| a.first()).and_then(Option::as_ref);
                    if let Some(mut message) = first.and_then(crate::bridge::cef_backed::page_bytes) {
                        if let Some(frame) = cef::v8_context_get_current_context().and_then(|c| c.frame()) {
                            frame.send_process_message(cef::ProcessId::BROWSER, Some(&mut message));
                        }
                        return 1;
                    }
                    let text = arguments
                        .and_then(|a| a.first())
                        .and_then(Option::as_ref)
                        .filter(|v| v.is_string() != 0)
                        .map(|v| cef::CefString::from(&v.string_value()).to_string());
                    let Some(text) = text else {
                        if let Some(e) = exception {
                            e.try_set("postMessage takes one string or ArrayBuffer");
                        }
                        return 1;
                    };
                    let frame = cef::v8_context_get_current_context().and_then(|c| c.frame());
                    let name: cef::CefString = super::PAGE_MESSAGE.into();
                    if let (Some(frame), Some(mut message)) = (frame, cef::process_message_create(Some(&name))) {
                        if let Some(list) = message.argument_list() {
                            let text: cef::CefString = text.as_str().into();
                            list.set_string(0, Some(&text));
                        }
                        frame.send_process_message(cef::ProcessId::BROWSER, Some(&mut message));
                    }
                    1
                })
            }
        }
    }

    cef::wrap_render_process_handler! {
        pub(crate) struct WeldRenderProcessHandler {}

        impl RenderProcessHandler {
            // The page bridge (scheme.rs), in main frames only: a child
            // frame (a sandboxed plugin's) gets nothing.
            fn on_context_created(
                &self,
                _browser: Option<&mut cef::Browser>,
                frame: Option<&mut cef::Frame>,
                context: Option<&mut cef::V8Context>,
            ) {
                crate::callback_boundary(|| {
                    let (Some(bridge), Some(frame), Some(context)) = (crate::scheme::page_bridge(), frame, context) else {
                        return;
                    };
                    if frame.is_main() == 0 {
                        return;
                    }
                    let Some(global) = context.global() else { return };
                    let mut handler = WeldBridgeHandler::new();
                    let Some(object) = cef::v8_value_create_object(None, None) else {
                        return;
                    };
                    for name in ["postMessage", "map", "read", "write", "kind", "view"] {
                        let fname: cef::CefString = name.into();
                        if let Some(mut function) = cef::v8_value_create_function(Some(&fname), Some(&mut handler)) {
                            object.set_value_bykey(Some(&fname), Some(&mut function), cef::V8Propertyattribute::default());
                        }
                    }
                    // what the host posts as process messages (bridge.rs) arrives
                    // as `post_web_message`'s does: a `message` event on window
                    let code: cef::CefString = DELIVER.into();
                    let url: cef::CefString = "weld://deliver".into();
                    let (mut deliver, mut exception) = (None, None);
                    if context.eval(Some(&code), Some(&url), 0, Some(&mut deliver), Some(&mut exception)) != 0
                        && let Some(mut deliver) = deliver
                    {
                        let key: cef::CefString = DELIVER_KEY.into();
                        object.set_value_bykey(Some(&key), Some(&mut deliver), cef::V8Propertyattribute::default());
                    }
                    let mut object = object;
                    let key: cef::CefString = bridge.into();
                    global.set_value_bykey(Some(&key), Some(&mut object), cef::V8Propertyattribute::default());
                })
            }

            fn on_process_message_received(
                &self,
                _browser: Option<&mut cef::Browser>,
                frame: Option<&mut cef::Frame>,
                _source_process: cef::ProcessId,
                message: Option<&mut cef::ProcessMessage>,
            ) -> ::std::os::raw::c_int {
                crate::callback_boundary(|| {
                    let (Some(frame), Some(message)) = (frame, message) else {
                        return 0;
                    };
                    let name = cef::CefString::from(&message.name()).to_string();
                    if name == crate::bridge::HOST_TEXT || name == crate::bridge::HOST_BINARY {
                        deliver(frame, message, name == crate::bridge::HOST_BINARY);
                        return 1;
                    }
                    if name != EVAL_REQUEST {
                        return 0;
                    }
                    let Some(args) = message.argument_list() else {
                        return 0;
                    };
                    let id = cef::CefString::from(&args.string(0)).to_string();
                    let script = cef::CefString::from(&args.string(1)).to_string();

                    // Evaluation has to happen inside the frame's V8 context, and
                    // that context only exists here, in the renderer process.
                    let (ok, payload) = match frame.v8_context() {
                        Some(ctx) => {
                            let code: cef::CefString = super::wrap_script(&script).as_str().into();
                            let url: cef::CefString = "weld://eval".into();
                            let mut retval: Option<cef::V8Value> = None;
                            let mut exception: Option<cef::V8Exception> = None;
                            let ran = ctx.eval(
                                Some(&code),
                                Some(&url),
                                0,
                                Some(&mut retval),
                                Some(&mut exception),
                            );
                            if ran != 0 {
                                let value = retval
                                    .as_ref()
                                    .filter(|v| v.is_string() != 0)
                                    .map(|v| cef::CefString::from(&v.string_value()).to_string())
                                    .unwrap_or_else(|| "null".to_owned());
                                (1, value)
                            } else {
                                let message = exception
                                    .as_ref()
                                    .map(|e| cef::CefString::from(&e.message()).to_string())
                                    .unwrap_or_else(|| "script evaluation failed".to_owned());
                                (0, message)
                            }
                        }
                        None => (0, "frame has no V8 context".to_owned()),
                    };

                    let name: cef::CefString = EVAL_RESULT.into();
                    if let Some(mut reply) = cef::process_message_create(Some(&name)) {
                        if let Some(list) = reply.argument_list() {
                            let id: cef::CefString = id.as_str().into();
                            list.set_string(0, Some(&id));
                            list.set_int(1, ok);
                            let payload: cef::CefString = payload.as_str().into();
                            list.set_string(2, Some(&payload));
                        }
                        frame.send_process_message(cef::ProcessId::BROWSER, Some(&mut reply));
                    }
                    1
                })
            }
        }
    }

    /// The function that raises a host's post on the page, kept on the bridge.
    const DELIVER: &str = "(function(data){window.dispatchEvent(new MessageEvent('message',{data:data,origin:'weld'}));})";
    const DELIVER_KEY: &str = "_deliver";

    // A host's post as a process message (bridge.rs): its text, or its
    // bytes as an `ArrayBuffer`, given to the bridge's `_deliver`.
    fn deliver(frame: &mut cef::Frame, message: &mut cef::ProcessMessage, binary: bool) {
        let Some(context) = frame.v8_context() else {
            return;
        };
        if context.enter() == 0 {
            return;
        }
        let data = if binary {
            crate::bridge::cef_backed::with_bytes(message, crate::bridge::cef_backed::array_buffer)
        } else {
            let text = message.argument_list().map(|l| l.string(0));
            text.and_then(|t| cef::v8_value_create_string(Some(&cef::CefString::from(&t))))
        };
        let bridge = crate::scheme::page_bridge().map(cef::CefString::from);
        let deliver = context
            .global()
            .and_then(|g| g.value_bykey(bridge.as_ref()))
            .and_then(|b| b.value_bykey(Some(&DELIVER_KEY.into())));
        if let (Some(deliver), Some(data)) = (deliver, data) {
            let mut context = context.clone();
            let _ = deliver.execute_function_with_context(
                Some(&mut context),
                None,
                Some(&[Some(data)]),
            );
        }
        context.exit();
    }

    cef::wrap_app! {
        pub(crate) struct WeldApp {
            switches: Arc<Vec<(String, Option<String>)>>,
            render_process_handler: cef::RenderProcessHandler,
        }

        impl App {
            // Every process: the host's schemes (scheme.rs).
            fn on_register_custom_schemes(&self, registrar: Option<&mut cef::SchemeRegistrar>) {
                crate::callback_boundary(|| {
                    if let Some(registrar) = registrar {
                        crate::scheme::cef_backed::add_to(registrar);
                    }
                })
            }

            fn render_process_handler(&self) -> Option<cef::RenderProcessHandler> {
                crate::callback_boundary(|| Some(self.render_process_handler.clone()))
            }

            fn on_before_command_line_processing(
                &self,
                _process_type: Option<&cef::CefString>,
                command_line: Option<&mut cef::CommandLine>,
            ) {
                crate::callback_boundary(|| {
                    use cef::ImplCommandLine;
                    let Some(cmd) = command_line else {
                        return;
                    };
                    for (name, value) in self.switches.iter() {
                        let name: cef::CefString = name.as_str().into();
                        match value {
                            Some(value) => {
                                let value: cef::CefString = value.as_str().into();
                                cmd.append_switch_with_value(Some(&name), Some(&value));
                            }
                            None => cmd.append_switch(Some(&name)),
                        }
                    }
                })
            }
        }
    }

    impl WeldApp {
        pub(crate) fn build(switches: Arc<Vec<(String, Option<String>)>>) -> cef::App {
            Self::new(switches, WeldRenderProcessHandler::new())
        }
    }
}

#[cfg(feature = "cef-runtime")]
pub(crate) use cef_backed::WeldApp;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_expression_survives_wrapping() {
        assert!(wrap_script("2+2").contains("return (2+2)"));
    }

    #[test]
    fn undefined_is_normalised_to_json_null() {
        // JSON.stringify(undefined) is undefined, not a string, so without this
        // the renderer would have nothing to send back.
        assert!(wrap_script("whatever").contains("__weld === undefined"));
    }

    #[test]
    fn accepted_scripts_settle_once_and_duplicate_ids_are_refused() {
        let events = Arc::new(WebEventQueue::default());
        let scripts = PendingScripts::new(events.clone());
        let id = WebRequestId::new(u64::MAX);
        scripts.begin(id).unwrap();
        assert!(scripts.begin(id).is_err());
        scripts.complete(id, Ok("4".into()));
        scripts.complete(id, Ok("duplicate".into()));
        assert!(matches!(
            events.poll(),
            Some(CefSurfaceEvent::ScriptCompleted { id: seen, result: Ok(value) })
                if seen == id && value == "4"
        ));
        assert!(events.poll().is_none());
    }

    #[test]
    fn renderer_loss_fails_pending_scripts_in_acceptance_order() {
        let events = Arc::new(WebEventQueue::default());
        let scripts = PendingScripts::new(events.clone());
        scripts.begin(WebRequestId::new(8)).unwrap();
        scripts.begin(WebRequestId::new(3)).unwrap();
        scripts.fail_all("renderer exited");
        for expected in [8, 3] {
            assert!(matches!(
                events.poll(),
                Some(CefSurfaceEvent::ScriptCompleted { id, result: Err(reason) })
                    if id.get() == expected && reason == "renderer exited"
            ));
        }
        assert!(events.poll().is_none());
    }

    #[test]
    fn synchronous_send_refusal_emits_no_completion() {
        let events = Arc::new(WebEventQueue::default());
        let scripts = PendingScripts::new(events.clone());
        let id = WebRequestId::new(21);
        scripts.begin(id).unwrap();
        scripts.abort(id);
        scripts.fail_all("renderer exited");
        assert!(events.poll().is_none());
        scripts.begin(id).unwrap();
    }
}
