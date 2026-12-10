// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

// cSpell: ignore androidwindowadapter javahelper
#![doc = include_str!("README.md")]
#![doc(html_logo_url = "https://slint.dev/logo/slint-logo-square-light.svg")]
#![cfg_attr(not(target_os = "android"), allow(rustdoc::broken_intra_doc_links))]
#![cfg(target_os = "android")]
#![cfg_attr(slint_nightly_test, feature(non_exhaustive_omitted_patterns_lint))]
#![cfg_attr(slint_nightly_test, warn(non_exhaustive_omitted_patterns))]

mod androidwindowadapter;
mod javahelper;
mod vsync;

#[cfg(all(not(feature = "aa-06"), feature = "aa-05"))]
pub use android_activity_05 as android_activity;
#[cfg(feature = "aa-06")]
pub use android_activity_06 as android_activity;

#[cfg(all(not(feature = "aa-06"), feature = "aa-05"))]
use ndk_08 as ndk;
#[cfg(feature = "aa-06")]
use ndk_09 as ndk;

pub use android_activity::AndroidApp;
use android_activity::PollEvent;
use androidwindowadapter::AndroidWindowAdapter;
use core::ops::ControlFlow;
use core::time::Duration;
use i_slint_core::api::{EventLoopError, PlatformError};
use i_slint_core::platform::{Clipboard, WindowAdapter};
use i_slint_renderer_skia::SkiaRendererExt;
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};

thread_local! {
    static CURRENT_WINDOW: RefCell<Weak<AndroidWindowAdapter>> = RefCell::new(Default::default());
}

pub struct AndroidPlatform {
    app: AndroidApp,
    window: Rc<AndroidWindowAdapter>,
    event_listener: Option<Box<dyn Fn(&PollEvent<'_>)>>,
    context: core::cell::OnceCell<i_slint_core::SlintContextWeak>,
}

impl AndroidPlatform {
    /// Instantiate a new Android backend given the [`android_activity::AndroidApp`]
    ///
    /// Pass the returned value to [`slint::platform::set_platform()`](`i_slint_core::platform::set_platform()`)
    ///
    /// # Example
    /// ```
    /// #[cfg(target_os = "android")]
    /// #[unsafe(no_mangle)]
    /// fn android_main(app: i_slint_backend_android_activity::AndroidApp) {
    ///     slint::platform::set_platform(Box::new(
    ///         i_slint_backend_android_activity::AndroidPlatform::new(app),
    ///     ))
    ///     .unwrap();
    ///     // ... your slint application ...
    /// }
    /// ```
    pub fn new(app: AndroidApp) -> Self {
        let window = AndroidWindowAdapter::new(app.clone());
        CURRENT_WINDOW.set(Rc::downgrade(&window));
        Self { app, window, event_listener: None, context: Default::default() }
    }

    /// Instantiate a new Android backend given the [`android_activity::AndroidApp`]
    /// and a function to process the events.
    ///
    /// This is the same as [`AndroidPlatform::new()`], but it allow you to get notified
    /// of events.
    ///
    /// Pass the returned value to [`slint::platform::set_platform()`](`i_slint_core::platform::set_platform()`)
    ///
    /// # Example
    /// ```
    /// #[cfg(target_os = "android")]
    /// #[unsafe(no_mangle)]
    /// fn android_main(app: i_slint_backend_android_activity::AndroidApp) {
    ///     slint::platform::set_platform(Box::new(
    ///         i_slint_backend_android_activity::AndroidPlatform::new_with_event_listener(
    ///             app,
    ///             |event| { eprintln!("got event {event:?}") }
    ///         ),
    ///     ))
    ///     .unwrap();
    ///     // ... your slint application ...
    /// }
    /// ```
    pub fn new_with_event_listener(
        app: AndroidApp,
        listener: impl Fn(&PollEvent<'_>) + 'static,
    ) -> Self {
        let mut this = Self::new(app);
        this.event_listener = Some(Box::new(listener));
        this
    }
}

impl i_slint_core::platform::Platform for AndroidPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
    fn run_event_loop(&self) -> Result<(), PlatformError> {
        let ctx = self
            .context
            .get()
            .and_then(|ctx| ctx.upgrade())
            .expect("the event loop runs inside the context that owns this platform");
        let vsync = vsync::VsyncDriver::new(self.app.create_waker());
        loop {
            let mut timeout = ctx.duration_until_next_timer_update();
            // While animating, the vsync thread wakes this loop at each display refresh
            // so rendering tracks the refresh rate instead of a fixed poll timeout.
            let animating = self.window.window.has_active_animations();
            vsync.set_animating(animating);
            if animating && !vsync.is_driving() {
                // The vsync thread is not driving frames (still starting, or unavailable);
                // fall back to a periodic wakeup so animations still advance.
                let frame_duration = Duration::from_millis(10);
                timeout = Some(timeout.map_or(frame_duration, |x| x.min(frame_duration)));
            }
            // `request_redraw()` only raises the flag, so a request issued outside the
            // poll would otherwise wait here for an unrelated wakeup.
            if self.window.pending_redraw.get() {
                timeout = Some(Duration::ZERO);
            }
            let mut r = Ok(ControlFlow::Continue(()));
            self.app.poll_events(timeout, |e| {
                ctx.update_timers_and_animations();
                r = self.window.process_event(&e);
                if let Some(event_listener) = &self.event_listener {
                    event_listener(&e)
                }
            });
            if r?.is_break() {
                break;
            }
            if self.window.pending_redraw.take() {
                self.window.do_render()?;
            }
        }
        Ok(())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn i_slint_core::platform::EventLoopProxy>> {
        Some(Box::new(AndroidEventLoopProxy {
            event_queue: self.window.event_queue.clone(),
            waker: self.app.create_waker(),
        }))
    }

    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        if clipboard == Clipboard::DefaultClipboard {
            self.window
                .java_helper
                .set_clipboard(text)
                .unwrap_or_else(|e| javahelper::print_jni_error(&self.app, e));
        }
    }

    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        if clipboard == Clipboard::DefaultClipboard {
            self.window
                .java_helper
                .get_clipboard()
                .unwrap_or_else(|e| javahelper::print_jni_error(&self.app, e))
        } else {
            None
        }
    }

    fn bind_context(&self, ctx: i_slint_core::SlintContextWeak, _: i_slint_core::InternalToken) {
        let _ = self.context.set(ctx.clone());
        let ctx = ctx.upgrade().expect("bind_context called while the SlintContext is still alive");
        let night_mode = self
            .window
            .java_helper
            .color_scheme()
            .unwrap_or_else(|e| javahelper::print_jni_error(&self.app, e));
        self.window.java_helper.set_system_colors(&ctx, night_mode);
        self.window.java_helper.set_motion_preference(&ctx);
        if let Ok(scale) = self.window.java_helper.font_scale()
            && let Some(size) = javahelper::font_scale_to_logical_length(scale)
        {
            ctx.set_platform_default_font_size(Some(size));
        }
    }

    fn long_press_interval(&self, _: i_slint_core::InternalToken) -> Duration {
        self.window.java_helper.long_press_timeout().unwrap_or(Duration::from_millis(500))
    }
}

enum Event {
    Quit,
    Other(Box<dyn FnOnce() + Send + 'static>),
}

type EventQueue = Arc<Mutex<Vec<Event>>>;

struct AndroidEventLoopProxy {
    event_queue: EventQueue,
    waker: android_activity::AndroidAppWaker,
}

impl i_slint_core::platform::EventLoopProxy for AndroidEventLoopProxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        self.event_queue.lock().unwrap().push(Event::Quit);
        self.waker.wake();
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), EventLoopError> {
        self.event_queue.lock().unwrap().push(Event::Other(event));
        self.waker.wake();
        Ok(())
    }
}

pub fn set_requested_graphics_api(
    requested_graphics_api: Option<i_slint_core::graphics::RequestedGraphicsAPI>,
) -> Result<(), PlatformError> {
    let Some(adapter) = CURRENT_WINDOW.with_borrow(|x| x.upgrade()) else {
        return Err(format!("On Android a graphics API for Slint can only be requested after calling slint::android::init()").into());
    };
    adapter.set_requested_graphics_api(requested_graphics_api);
    Ok(())
}

/// Whisker: the message box as Android's own text box (an `EditText` laid
/// over the window), so selecting, its handles and menu, the keyboard and
/// pasting behave as in any other app. Call these from Slint's event loop.
pub mod native_box {
    use super::CURRENT_WINDOW;
    use std::cell::RefCell;

    /// What the box says back: the text typed, how tall its text is (in
    /// logical pixels), and whether it has the focus.
    pub struct Handlers {
        pub changed: Box<dyn Fn(String)>,
        pub height: Box<dyn Fn(f32)>,
        pub focused: Box<dyn Fn(bool)>,
        /// Pictures or files pasted (or sent by the keyboard): open
        /// descriptors, now the handler's to own, with their names.
        pub files: Box<dyn Fn(Vec<(i32, String)>)>,
    }

    thread_local! {
        static HANDLERS: RefCell<Option<Handlers>> = const { RefCell::new(None) };
        /// What was last sent, so the same isn't sent again.
        static LAST: RefCell<Last> = RefCell::new(Last::default());
    }

    #[derive(Default)]
    struct Last {
        place: Option<(bool, i32, i32, i32, i32, i32)>,
        style: Option<([i32; 5], u32, String)>,
        /// The text as typed in the box (and as last set).
        text: Option<String>,
    }

    pub fn set_handlers(handlers: Handlers) {
        HANDLERS.with_borrow_mut(|h| *h = Some(handlers));
    }

    fn with_window(f: impl FnOnce(&super::AndroidWindowAdapter, f32)) {
        if let Some(w) = CURRENT_WINDOW.with_borrow(|x| x.upgrade()) {
            let scale = w.window.scale_factor();
            f(&w, scale);
        }
    }

    /// Shows the box over the window at (`x`, `y`), `w` by `h` (logical
    /// pixels, as Slint's `absolute-position`), or hides it. Its text area
    /// is never taller than `most`.
    pub fn place(shown: bool, x: f32, y: f32, w: f32, h: f32, most: f32) {
        with_window(|win, scale| {
            // In the box's window's frame, which (like the selection
            // handles') starts where Slint's layout does, under the status bar.
            let o = win.offset.get();
            let (ox, oy) = (o.x, o.y);
            let at = if shown {
                (true, (x * scale).round() as i32 + ox, (y * scale).round() as i32 + oy, (w * scale).round() as i32, (h * scale).round() as i32, (most * scale).round() as i32)
            } else {
                (false, 0, 0, 0, 0, 0)
            };
            if LAST.with_borrow(|l| l.place == Some(at)) {
                return;
            }
            LAST.with_borrow_mut(|l| l.place = Some(at));
            // The box's padding around its text (Whisker's composer: 14 by 10):
            // the box's window covers it too, so a finger there reaches the text.
            let pad = ((14.0 * scale).round() as i32, (10.0 * scale).round() as i32);
            let _ = win.java_helper.box_place(at.0, at.1, at.2, at.3, at.4, at.5, pad);
        });
    }

    /// Colours (ARGB), the text size (logical pixels) and what it says when empty.
    /// `colors`: text, hint, selection, the box's own and its edge (ARGB).
    pub fn style(colors: [u32; 5], text_size: f32, hint: &str) {
        with_window(|win, scale| {
            let px = text_size * scale;
            let s = (colors.map(|c| c as i32), px.to_bits(), hint.to_owned());
            if LAST.with_borrow(|l| l.style.as_ref() == Some(&s)) {
                return;
            }
            let _ = win.java_helper.box_style(s.0, px, hint);
            LAST.with_borrow_mut(|l| l.style = Some(s));
        });
    }

    /// Sets the box's text, with the cursor at byte `cursor` (`None`: at the
    /// end when the text changes, else where it is). Nothing is sent when
    /// it's the text the box has (what was typed comes back to here as
    /// the draft, and mustn't be set again over what's typed since).
    pub fn set_text(text: &str, cursor: Option<usize>) {
        if cursor.is_none() && LAST.with_borrow(|l| l.text.as_deref() == Some(text)) {
            return;
        }
        LAST.with_borrow_mut(|l| l.text = Some(text.to_owned()));
        let cursor = cursor.map_or(-1, |b| {
            let b = b.min(text.len());
            let b = (0..=b).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
            text[..b].encode_utf16().count() as i32
        });
        with_window(|win, _| {
            let _ = win.java_helper.box_set_text(text, cursor);
        });
    }

    /// Puts the focus in the box (with the keyboard), or takes it away.
    pub fn focus(on: bool) {
        with_window(|win, _| {
            let _ = win.java_helper.box_focus(on);
        });
    }

    pub(crate) fn changed(text: String) {
        LAST.with_borrow_mut(|l| l.text = Some(text.clone()));
        HANDLERS.with_borrow(|h| {
            if let Some(h) = h {
                (h.changed)(text);
            }
        });
    }

    pub(crate) fn height(px: i32) {
        let mut logical = px as f32;
        with_window(|_, scale| logical = px as f32 / scale);
        HANDLERS.with_borrow(|h| {
            if let Some(h) = h {
                (h.height)(logical);
            }
        });
    }

    pub(crate) fn files(files: Vec<(i32, String)>) {
        HANDLERS.with_borrow(|h| match h {
            Some(h) => (h.files)(files),
            None => {
                for (fd, _) in files {
                    // SAFETY: handed to us to own; dropping closes it.
                    drop(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) });
                }
            }
        });
    }

    pub(crate) fn focused(on: bool) {
        HANDLERS.with_borrow(|h| {
            if let Some(h) = h {
                (h.focused)(on);
            }
        });
    }
}
