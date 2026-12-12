//! What both video players share (ffmpeg on desktops, the phone's own
//! decoders on Android): the sizes pictures are made at, the numbering of
//! starts, looping, and fitting a frame.

use crate::{AppWindow, Player};
use slint::{ComponentHandle, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Biggest picture made for a video in its message.
pub const MAX_PX: (u32, u32) = (960, 720);
/// Biggest picture made for a video shown big over the window.
pub const MAX_LARGE_PX: (u32, u32) = (1600, 900);

/// How many starts there have been, of every video: each gets a number of
/// its own (what's kept by number outlives a video).
pub static STARTS: AtomicU64 = AtomicU64::new(0);
/// The last start (`Playing::generation`) that showed a picture (or, on
/// Android, played sound).
pub static SHOWN: AtomicU64 = AtomicU64::new(0);
/// Videos start over when they end.
pub static LOOP: AtomicBool = AtomicBool::new(false);

/// A new start's number.
pub fn next_start() -> u64 {
    STARTS.fetch_add(1, Ordering::Relaxed) + 1
}

/// Whether videos start over when they end.
pub fn looping() -> bool {
    LOOP.load(Ordering::Relaxed)
}

/// Start `generation` has shown something.
pub fn shown(generation: u64) {
    SHOWN.store(generation, Ordering::Relaxed);
}

/// Whether start `generation` has shown nothing yet.
pub fn not_shown(generation: u64) -> bool {
    SHOWN.load(Ordering::Relaxed) != generation
}

/// Turns playing videos over and over on or off.
pub fn toggle_loop(ui: &Weak<AppWindow>) {
    let on = !LOOP.fetch_xor(true, Ordering::Relaxed);
    let _ = ui.upgrade_in_event_loop(move |u| u.global::<Player>().set_looping(on));
}

/// Frame size: a `width` × `height` video turned by `rotation` degrees,
/// fitted in `max`, in even numbers.
pub fn frame_size(width: u32, height: u32, rotation: i32, max: (u32, u32)) -> (u32, u32) {
    let (w, h) = if rotation == 90 || rotation == 270 { (height, width) } else { (width, height) };
    let (w, h) = (f64::from(w.max(2)), f64::from(h.max(2)));
    let scale = (f64::from(max.0) / w).min(f64::from(max.1) / h).min(1.0);
    let even = |v: f64| ((v * scale) as u32).max(2) & !1;
    (even(w), even(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_fit_and_stay_even() {
        assert_eq!(frame_size(1920, 1080, 0, MAX_PX), (960, 540));
        assert_eq!(frame_size(641, 361, 0, MAX_PX), (640, 360));
        assert_eq!(frame_size(1080, 1920, 0, MAX_PX), (404, 720));
        assert_eq!(frame_size(1920, 1080, 90, MAX_PX), (404, 720));
        assert_eq!(frame_size(1920, 1080, 0, MAX_LARGE_PX), (1600, 900));
    }
}
