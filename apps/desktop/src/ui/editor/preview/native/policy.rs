//! Deliberately no host bindings or message channel. Only one synthetic
//! document response can succeed, even if the document changes its own CSP.
use super::{Progress, Session};
use std::{cell::Cell, rc::Rc};
use webview2_com::{self as web, Microsoft::Web::WebView2::Win32::*};
use windows::{
    Win32::System::Com::IStream,
    core::{BOOL, Interface, PCWSTR, PWSTR, Result, w},
};

pub(super) const ENTRY: PCWSTR = w!("https://openo1-preview.invalid/index.html");
const HEADERS: PCWSTR = w!(
    "Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-DNS-Prefetch-Control: off\r\nX-Content-Type-Options: nosniff\r\nPermissions-Policy: camera=(), microphone=(), geolocation=(), display-capture=(), payment=(), clipboard-read=(), clipboard-write=(), usb=(), serial=(), hid=(), fullscreen=()\r\nContent-Security-Policy: sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; connect-src 'none'; frame-src 'none'; object-src 'none'; worker-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n"
);

fn is_entry(uri: PWSTR) -> bool {
    web::take_pwstr(uri) == "https://openo1-preview.invalid/index.html"
}

pub(super) fn install(
    session: &Rc<Session>,
    ctrl: &ICoreWebView2Controller,
    view: &ICoreWebView2,
    env: ICoreWebView2Environment,
    stream: IStream,
) -> Result<()> {
    // SAFETY: installation and all callbacks execute on the UI STA. Require
    // modern interception APIs. A missing capability aborts before Navigate.
    unsafe {
        ctrl.cast::<ICoreWebView2Controller4>()?
            .SetAllowExternalDrop(false)?;
        let settings = view.Settings()?.cast::<ICoreWebView2Settings6>()?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetAreDefaultScriptDialogsEnabled(false)?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetAreBrowserAcceleratorKeysEnabled(false)?;
        settings.SetIsGeneralAutofillEnabled(false)?;
        settings.SetIsPasswordAutosaveEnabled(false)?;
        settings.SetIsBuiltInErrorPageEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.SetIsSwipeNavigationEnabled(false)?;

        let api = view.cast::<ICoreWebView2_22>()?;
        let mut token = 0;
        api.add_NewWindowRequested(
            &web::NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        api.add_DownloadStarting(
            &web::DownloadStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        api.add_LaunchingExternalUriScheme(
            &web::LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        api.add_PermissionRequested(
            &web::PermissionRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        api.add_FrameNavigationStarting(
            &web::NavigationStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;

        let navigation = Rc::new(Cell::new(None));
        let first = navigation.clone();
        api.add_NavigationStarting(
            &web::NavigationStartingEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                    if first.get().is_none() {
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        if is_entry(uri) {
                            let mut id = 0;
                            args.NavigationId(&mut id)?;
                            first.set(Some(id));
                            args.SetCancel(false)?;
                        }
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        // Use Microsoft's in-memory IStream response, avoiding NavigateToString's
        // 2 MiB ceiling. Construct it once and relinquish it on the first request.
        let mut response = Some(env.CreateWebResourceResponse(&stream, 200, w!("OK"), HEADERS)?);
        let denied = env.CreateWebResourceResponse(
            None,
            403,
            w!("Forbidden"),
            w!("Cache-Control: no-store\r\n"),
        )?;
        api.AddWebResourceRequestedFilterWithRequestSourceKinds(
            w!("*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
        )?;
        api.add_WebResourceRequested(
            &web::WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    args.SetResponse(&denied)?;
                    if response.is_some() {
                        let mut uri = PWSTR::null();
                        args.Request()?.Uri(&mut uri)?;
                        if is_entry(uri)
                            && let Some(page) = response.take()
                        {
                            args.SetResponse(&page)?;
                        }
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        let owner = Rc::downgrade(session);
        api.add_NavigationCompleted(
            &web::NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                if let (Some(owner), Some(args)) = (owner.upgrade(), args) {
                    let mut id = 0;
                    args.NavigationId(&mut id)?;
                    if Some(id) == navigation.get() {
                        let mut success = BOOL::default();
                        args.IsSuccess(&mut success)?;
                        owner.report(if success.as_bool() {
                            Progress::Loaded
                        } else {
                            Progress::Failed("预览加载失败，请重新运行。", 0)
                        });
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        let owner = Rc::downgrade(session);
        api.add_ProcessFailed(
            &web::ProcessFailedEventHandler::create(Box::new(move |_, _| {
                if let Some(owner) = owner.upgrade() {
                    owner.report(Progress::Failed("预览进程已退出，请重新运行。", 0));
                }
                Ok(())
            })),
            &mut token,
        )?;

        let owner = Rc::downgrade(session);
        ctrl.add_MoveFocusRequested(
            &web::MoveFocusRequestedEventHandler::create(Box::new(move |_, args| {
                if let (Some(owner), Some(args)) = (owner.upgrade(), args) {
                    let mut reason = COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC;
                    args.Reason(&mut reason)?;
                    if reason != COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC {
                        args.SetHandled(true)?;
                        owner
                            .slot
                            .tabbed_out(reason == COREWEBVIEW2_MOVE_FOCUS_REASON_PREVIOUS);
                        owner.handle.wake();
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}
