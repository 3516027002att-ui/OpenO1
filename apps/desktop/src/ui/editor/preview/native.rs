//! WebView2 and Rune share the main STA. Every COM completion returns directly
//! to the existing message loop, without wait_with_pump or a second UI thread.
mod policy;

use super::{Language, Lifetime};
use crate::ui::Root;
use rune::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rune::{AppHandle, NativeView};
use std::cell::{Cell, OnceCell};
use std::rc::Rc;
use std::sync::Arc;
use webview2_com::{self as web, Microsoft::Web::WebView2::Win32::*};
use windows::{
    Win32::{
        Foundation::{E_HANDLE, E_POINTER, HWND, RECT},
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IStream,
        },
        UI::{Shell::SHCreateMemStream, WindowsAndMessaging::GetClientRect},
    },
    core::{AgileReference, Error, HSTRING, Interface, PCWSTR, Result as WinResult, w},
};

pub(super) struct Prepared {
    page: AgileReference<IStream>,
    profile: Profile,
}

pub(super) fn prepare(
    lang: Language,
    source: Arc<str>,
    jobs: Arc<Lifetime>,
) -> Result<Prepared, String> {
    let rendered;
    let page = match lang {
        Language::Html => source.as_ref(),
        Language::Module | Language::Script => {
            let mime = if matches!(lang, Language::Module) {
                "\"module\""
            } else {
                "\"text/javascript\""
            };
            // The text goes in a JS string literal, then into script.textContent.
            // Escape '<' too, so text such as </script> survives HTML parsing.
            let source = serde_json::to_string(source.as_ref()).map_err(|_| "脚本编码失败。")?;
            rendered = include_str!("script.html")
                .replacen("OPENO1_TYPE", mime, 1)
                .replacen("OPENO1_SOURCE", &source.replace('<', "\\u003c"), 1);
            rendered.as_str()
        }
    };
    if u32::try_from(page.len()).is_err() {
        return Err("超出 Windows 内存流所支持的长度。".into());
    }
    // SAFETY: construct and copy the memory stream on the worker's COM
    // apartment. Only the agile reference crosses into Rune's UI apartment.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|_| "无法初始化预览线程。")?;
    let _guard = Apartment;
    let stream =
        unsafe { SHCreateMemStream(Some(page.as_bytes())) }.ok_or("无法分配预览页面内存。")?;
    let page = AgileReference::new(&stream).map_err(|_| "无法准备预览页面。")?;
    let profile = tempfile::Builder::new()
        .prefix("openo1-preview-")
        .tempdir()
        .map_err(|_| "无法创建隔离的浏览器配置目录。")?;
    Ok(Prepared {
        page,
        profile: Profile {
            dir: Some(profile),
            jobs,
        },
    })
}

// Only WebView2's private profile lives here. The editor snapshot is never a
// file or URL argument. The browser can finish releasing files after Close.
struct Profile {
    dir: Option<tempfile::TempDir>,
    jobs: Arc<Lifetime>,
}

impl Drop for Profile {
    fn drop(&mut self) {
        let Some(mut dir) = self.dir.take() else {
            return;
        };
        let jobs = self.jobs.clone();
        let _ = rune::task::spawn("openo1-preview-cleanup", move || {
            use std::time::Duration;
            let _guard = jobs;
            for ms in [100, 200, 400, 800, 1600] {
                std::thread::sleep(Duration::from_millis(ms));
                if std::fs::remove_dir_all(dir.path()).is_ok() || !dir.path().exists() {
                    dir.disable_cleanup(true);
                    break;
                }
            }
        });
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balanced with CoInitializeEx on this thread, including S_FALSE.
        unsafe { CoUninitialize() }
    }
}

struct Controller(ICoreWebView2Controller);
impl Drop for Controller {
    fn drop(&mut self) {
        // SAFETY: always called on the creating STA, including failed setups.
        let _ = unsafe { self.0.Close() };
    }
}

#[derive(Clone, Copy)]
enum Progress {
    Creating,
    Loaded,
    Failed(&'static str, i32),
}

struct Session {
    // Keep the HWND, private profile and apartment alive through asynchronous
    // creation. Event handlers registered on the controller only hold Weak.
    controller: OnceCell<Controller>,
    slot: NativeView,
    active: Cell<bool>,
    progress: Cell<Progress>,
    handle: AppHandle<Root>,
    _profile: Profile,
    _sta: Apartment,
}

pub(super) struct Browser(Rc<Session>);

impl Drop for Browser {
    fn drop(&mut self) {
        // Late environment/controller completions must never navigate.
        self.0.active.set(false);
    }
}

impl Browser {
    pub(super) fn new(
        slot: &NativeView,
        page: Prepared,
        handle: AppHandle<Root>,
    ) -> Result<Self, String> {
        let data = HSTRING::from(page.profile.dir.as_ref().ok_or("预览配置不可用。")?.path());
        // SAFETY: WebView2 is only created on Rune's window thread. The guard
        // remains alive until all completion callbacks have released the slot.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|_| "无法初始化预览窗口。")?;
        let session = Rc::new(Session {
            controller: OnceCell::new(),
            slot: slot.clone(),
            active: Cell::new(true),
            progress: Cell::new(Progress::Creating),
            handle,
            _profile: page.profile,
            _sta: Apartment,
        });
        let creating = session.clone();
        let done = web::CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, env| {
                if creating.active.get() {
                    let result = result
                        .and_then(|_| env.ok_or_else(|| Error::from(E_POINTER)))
                        .and_then(|env| creating.create_controller(env, page.page));
                    if let Err(err) = result {
                        creating.fail("无法创建隔离浏览器，请检查 WebView2 运行时。", err);
                    }
                }
                Ok(())
            },
        ));
        let options: ICoreWebView2EnvironmentOptions =
            web::CoreWebView2EnvironmentOptions::default().into();
        // SAFETY: settings and environment are created on this STA. The static
        // flags do not contain document bytes, user paths or page-supplied data.
        let result: WinResult<()> = unsafe {
            options.SetAdditionalBrowserArguments(w!("--disable-background-networking --disable-sync --disable-quic --host-resolver-rules=\"MAP * ~NOTFOUND\" --force-webrtc-ip-handling-policy=disable_non_proxied_udp"))
                .and_then(|_| options.cast::<ICoreWebView2EnvironmentOptions3>())
                .and_then(|opts| opts.SetIsCustomCrashReportingEnabled(true))
                .and_then(|_| CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &data, &options, &done))
        };
        result
            .map_err(|e| format!("无法启动预览，请检查 WebView2 运行时。({:08X})", e.code().0))?;
        Ok(Self(session))
    }

    pub(super) fn resize(&self) {
        if let Some(ctrl) = self.0.controller.get()
            && let Err(err) = self.0.size(&ctrl.0)
        {
            self.0.fail("预览窗口不可用。", err);
        }
    }

    pub(super) fn ready(&self) -> Result<bool, String> {
        match self.0.progress.get() {
            Progress::Creating => Ok(false),
            Progress::Loaded => Ok(true),
            Progress::Failed(reason, code) => Err(if code == 0 {
                reason.to_owned()
            } else {
                format!("{reason} ({code:08X})")
            }),
        }
    }
}

impl Session {
    fn hwnd(&self) -> WinResult<HWND> {
        let handle = self
            .slot
            .window_handle()
            .map_err(|_| Error::from(E_HANDLE))?;
        match handle.as_raw() {
            RawWindowHandle::Win32(hwnd) if self.slot.in_window() => Ok(HWND(hwnd.hwnd.get() as _)),
            _ => Err(Error::from(E_HANDLE)),
        }
    }

    fn size(&self, ctrl: &ICoreWebView2Controller) -> WinResult<()> {
        let mut bounds = RECT::default();
        // SAFETY: Rune owns the parent HWND on this thread. GetClientRect
        // reports the actual backing pixels, including per-monitor scaling.
        unsafe {
            GetClientRect(self.hwnd()?, &mut bounds)?;
            ctrl.SetBounds(bounds)
        }
    }

    fn report(&self, progress: Progress) {
        if self.active.get() && !matches!(self.progress.get(), Progress::Failed(..)) {
            self.progress.set(progress);
            self.handle.wake();
        }
    }

    fn fail(&self, reason: &'static str, err: Error) {
        self.report(Progress::Failed(reason, err.code().0));
    }

    fn create_controller(
        self: &Rc<Self>,
        env: ICoreWebView2Environment,
        page: AgileReference<IStream>,
    ) -> WinResult<()> {
        let env10 = env.cast::<ICoreWebView2Environment10>()?;
        let pending = self.clone();
        let done = web::CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
            move |result, controller| {
                let controller = controller.map(Controller);
                if pending.active.get() {
                    let result = result
                        .and_then(|_| controller.ok_or_else(|| Error::from(E_POINTER)))
                        .and_then(|ctrl| pending.display(ctrl, env, page));
                    if let Err(err) = result {
                        pending.fail("无法初始化隔离预览，请更新 WebView2 后重试。", err);
                    }
                }
                Ok(())
            },
        ));
        // SAFETY: controller creation is asynchronous on the same STA. The
        // pending callback keeps the Rune slot (and therefore HWND) alive.
        unsafe {
            let options = env10.CreateCoreWebView2ControllerOptions()?;
            options.SetIsInPrivateModeEnabled(true)?;
            env10.CreateCoreWebView2ControllerWithOptions(self.hwnd()?, &options, &done)
        }
    }

    fn display(
        self: &Rc<Self>,
        ctrl: Controller,
        env: ICoreWebView2Environment,
        page: AgileReference<IStream>,
    ) -> WinResult<()> {
        self.size(&ctrl.0)?;
        // SAFETY: all controller and webview calls run on the creating STA.
        // Configure all restrictions before starting the first navigation.
        unsafe {
            let view = ctrl.0.CoreWebView2()?;
            policy::install(self, &ctrl.0, &view, env, page.resolve()?)?;
            ctrl.0.SetIsVisible(true)?;
            view.Navigate(policy::ENTRY)?;
        }
        self.controller
            .set(ctrl)
            .map_err(|_| Error::from(E_HANDLE))?;
        Ok(())
    }
}
