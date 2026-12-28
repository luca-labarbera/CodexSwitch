//! An on-demand system WebKit view. Commands are accepted only from the
//! signed bundle's main page, never from a network endpoint.
use crate::server::App;
use anyhow::{Context, Result, ensure};
use objc2::{
    DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString, NSURL,
};
use objc2_web_kit::{
    WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKWebView,
    WKWebViewConfiguration,
};
use serde_json::{Value, json};
use std::{cell::RefCell, path::PathBuf, sync::Arc};

struct State {
    app: Arc<App>,
    path: PathBuf,
    serial: u64,
    rt: tokio::runtime::Handle,
}
struct Panel {
    window: Retained<NSWindow>,
    view: Retained<WKWebView>,
    handler: Retained<Handler>,
}
thread_local! {static PANEL:RefCell<Option<Panel>>=const{RefCell::new(None)};}
define_class!(
    #[unsafe(super=NSObject)]
    #[thread_kind=MainThreadOnly]
    #[ivars=State]
    struct Handler;
    unsafe impl NSObjectProtocol for Handler {}
    unsafe impl NSWindowDelegate for Handler {
        #[unsafe(method(windowWillClose:))]
        fn closing(&self, _note: &NSNotification) {
            let serial = self.ivars().serial;
            dispatch2::DispatchQueue::main().exec_async(move || {
                PANEL.with_borrow_mut(|current| {
                    if current.as_ref().is_some_and(|p| {
                        p.handler.ivars().serial == serial && !p.window.isVisible()
                    }) {
                        current.take();
                    }
                })
            });
        }
    }
    unsafe impl WKScriptMessageHandler for Handler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        unsafe fn receive(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            let state = self.ivars();
            let frame = unsafe { message.frameInfo() };
            if !unsafe { frame.isMainFrame() } {
                return;
            }
            let Some(url) = unsafe { frame.request() }.URL() else {
                return;
            };
            if !url.isFileURL()
                || url
                    .path()
                    .is_none_or(|s| std::path::Path::new(&s.to_string()) != state.path)
            {
                return;
            }
            let Ok(body) = unsafe { message.body() }.downcast::<NSString>() else {
                return;
            };
            if body.len() > 65536 {
                return;
            }
            let Ok((id, method, args)) =
                serde_json::from_str::<(u64, String, Vec<Value>)>(&body.to_string())
            else {
                return;
            };
            let app = state.app.clone();
            let serial = state.serial;
            let runtime = state.rt.clone();
            state.rt.spawn_blocking(move || {
                let result = runtime.block_on(crate::control::call(&app, &method, args));
                let reply = match result {
                    Ok(value) => json!([id, true, value]),
                    Err(e) => json!([id, false, e.to_string()]),
                };
                let payload = serde_json::Value::String(reply.to_string());
                let script = format!("window.codexReply(...JSON.parse({payload}))");
                dispatch2::DispatchQueue::main().exec_async(move || {
                    PANEL.with_borrow(|current| {
                        if let Some(panel) = current
                            && panel.handler.ivars().serial == serial
                        {
                            unsafe {
                                panel.view.evaluateJavaScript_completionHandler(
                                    &NSString::from_str(&script),
                                    None,
                                )
                            }
                        }
                    })
                });
            });
        }
    }
);
pub fn open(mtm: MainThreadMarker, app: Arc<App>, rt: tokio::runtime::Handle) -> Result<()> {
    PANEL.with_borrow_mut(|current| -> Result<()> {
        if current.is_none() {
            let root = std::env::current_exe()?
                .parent()
                .and_then(|p| p.parent())
                .context("missing bundle")?
                .join("Resources/ui")
                .canonicalize()?;
            let path = root.join("index.html");
            ensure!(path.is_file(), "missing interface");
            let serial = uuid::Uuid::new_v4().as_u128() as u64;
            let obj = Handler::alloc(mtm).set_ivars(State {
                app,
                path: path.clone(),
                serial,
                rt,
            });
            let handler: Retained<Handler> = unsafe { msg_send![super(obj), init] };
            let cfg = unsafe { WKWebViewConfiguration::new(mtm) };
            unsafe {
                cfg.userContentController().addScriptMessageHandler_name(
                    ProtocolObject::from_ref(&*handler),
                    &NSString::from_str("codexSwitch"),
                )
            };
            let bounds = NSRect::new(NSPoint::new(0., 0.), NSSize::new(1160., 760.));
            let view = unsafe {
                WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), bounds, &cfg)
            };
            let style = NSWindowStyleMask::Titled
                | NSWindowStyleMask::Resizable
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable;
            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    bounds,
                    style,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            unsafe { window.setReleasedWhenClosed(false) };
            window.setTitle(&NSString::from_str("Codex Switch"));
            window.setContentMinSize(NSSize::new(960., 620.));
            window.setContentView(Some(&view));
            window.setDelegate(Some(ProtocolObject::from_ref(&*handler)));
            window.center();
            let url = |p: &std::path::Path| {
                NSURL::fileURLWithPath(&NSString::from_str(p.to_str().unwrap_or_default()))
            };
            unsafe { view.loadFileURL_allowingReadAccessToURL(&url(&path), &url(&root)) }
                .context("interface load failed")?;
            *current = Some(Panel {
                window,
                view,
                handler,
            });
        }
        current.as_ref().unwrap().window.makeKeyAndOrderFront(None);
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        Ok(())
    })
}
