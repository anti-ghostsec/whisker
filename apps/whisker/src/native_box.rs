//! On Android the message box is Android's own text box, laid over the one
//! Slint draws (see `NativeBox` in app.slint and `native_box` in the patched
//! Slint Android backend). Selecting, its handles and menu, the keyboard and
//! pasting then behave exactly as in any other app; Slint's own text box got
//! them wrong in ways patching never ended (it shrank under the text, its
//! handle slid the text away, a paste broke scrolling…).

use crate::{AppWindow, NativeBox};
use i_slint_backend_android_activity::native_box as android;
use slint::ComponentHandle;

pub fn install(ui: &AppWindow) {
    let nb = ui.global::<NativeBox>();
    nb.on_place(android::place);
    nb.on_style(|text, hint_color, highlight, fill, edge, size, hint| {
        let c = |c: slint::Color| c.as_argb_encoded();
        android::style([c(text), c(hint_color), c(highlight), c(fill), c(edge)], size, &hint);
    });
    nb.on_set_text(|text, cursor| android::set_text(&text, usize::try_from(cursor).ok()));
    nb.on_focus(android::focus);
    let (typed, tall, focus) = (ui.as_weak(), ui.as_weak(), ui.as_weak());
    android::set_handlers(android::Handlers {
        // What's typed is the draft, as if typed in Slint's box.
        changed: Box::new(move |text| {
            let Some(u) = typed.upgrade() else { return };
            if u.get_draft() != text.as_str() {
                u.set_draft(text.as_str().into());
                u.invoke_draft_edited(text.into());
            }
        }),
        height: Box::new(move |h| {
            if let Some(u) = tall.upgrade() {
                u.global::<NativeBox>().set_content_height(h);
            }
        }),
        focused: Box::new(move |on| {
            if let Some(u) = focus.upgrade() {
                u.global::<NativeBox>().set_focused(on);
            }
        }),
    });
    nb.set_on(true);
}
