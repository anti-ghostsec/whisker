//! Files going to other apps on Android (shared, or opened when Whisker
//! can't show them), and the apps they may go to.
//!
//! Whisker lists the apps itself, never people or chats (Android's own
//! Share menu puts recent chats first, a tap away from sending something to
//! the wrong person), and only the apps ticked in Settings when any are.
//! The file goes to the app as a link read from Whisker's memory (see
//! [`crate::droid::hand_out`]): it's never written to the phone's storage
//! on the way. Saving it (where you pick, unencrypted) is a separate choice.

use crate::settings::AppSettings;
use crate::{AppChoice, AppWindow, FileApps};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel, Weak};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Icons' size, in pixels.
pub const ICON_PX: i32 = 96;

/// Why a file is offered to other apps.
#[derive(Clone, Copy, PartialEq)]
pub enum How {
    /// Whisker can't show it: open it with an app, or save it.
    View,
    /// Shared.
    Share,
    /// "Save" was asked for: saving is confirmed here, with sending it to an
    /// app (which keeps it off the phone's storage) offered instead.
    Save,
}

/// A file waiting for the user to pick an app.
struct Offer {
    name: String,
    mime: String,
    bytes: Vec<u8>,
    view: bool,
    targets: Vec<crate::droid::Target>,
    /// More files shared with it, all at once (checked messages').
    more: Vec<(String, String, Vec<u8>)>,
}

static OFFER: Mutex<Option<Offer>> = Mutex::new(None);

/// An icon read by [`crate::droid::app_icon`], as a picture.
pub fn picture(rgba: Option<Vec<u8>>) -> Image {
    rgba.map(|p| Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&p, ICON_PX as u32, ICON_PX as u32))).unwrap_or_default()
}

fn status(ui: &Weak<AppWindow>, msg: String) {
    let _ = ui.upgrade_in_event_loop(move |u| u.set_status(msg.into()));
}

/// Wires the Settings list and the sheet's buttons.
pub fn install(ui: &AppWindow, settings: Arc<Mutex<AppSettings>>, data_dir: PathBuf) {
    let g = ui.global::<FileApps>();
    g.set_chosen(settings.lock().unwrap().share_apps.len() as i32);
    {
        let (w, settings) = (ui.as_weak(), settings.clone());
        g.on_choose(move || {
            let (w, chosen) = (w.clone(), settings.lock().unwrap().share_apps.clone());
            std::thread::spawn(move || {
                let apps = crate::droid::share_apps();
                // Ticked ones that aren't installed now stay ticked (and listed).
                let rows: Vec<(String, String, bool)> = apps.iter().map(|a| (a.id.clone(), a.name.clone(), chosen.contains(&a.id))).collect();
                let icons: Vec<Option<Vec<u8>>> = rows.iter().map(|(id, _, _)| crate::droid::app_icon(id, ICON_PX)).collect();
                let _ = w.upgrade_in_event_loop(move |u| {
                    let list: Vec<AppChoice> = rows
                        .into_iter()
                        .zip(icons)
                        .map(|((id, name, on), px)| AppChoice {
                            id: id.into(),
                            name: name.into(),
                            on,
                            icon: picture(px),
                        })
                        .collect();
                    let g = u.global::<FileApps>();
                    g.set_all(ModelRc::new(VecModel::from(list)));
                    g.set_choosing(true);
                });
            });
        });
    }
    {
        let (w, settings, dir) = (ui.as_weak(), settings.clone(), data_dir.clone());
        g.on_toggle(move |i| {
            let Some(u) = w.upgrade() else { return };
            let g = u.global::<FileApps>();
            let model = g.get_all();
            let Some(mut row) = model.row_data(i as usize) else { return };
            row.on = !row.on;
            let id = row.id.to_string();
            model.set_row_data(i as usize, row.clone());
            let mut st = settings.lock().unwrap();
            st.share_apps.retain(|p| p != &id);
            if row.on {
                st.share_apps.push(id);
            }
            let _ = st.save(&dir);
            g.set_chosen(st.share_apps.len() as i32);
        });
    }
    {
        let w = ui.as_weak();
        g.on_pick(move |i| {
            let Some(offer) = OFFER.lock().unwrap().take() else { return };
            if let Some(u) = w.upgrade() {
                u.global::<FileApps>().set_offering(false);
            }
            let Some(t) = offer.targets.get(i as usize).cloned() else { return };
            let w = w.clone();
            std::thread::spawn(move || {
                let Offer { name, mime, bytes, view, more, .. } = offer;
                let sent = if more.is_empty() {
                    crate::droid::hand_out(&name, &mime, bytes).is_some_and(|uri| crate::droid::send_to(&t.id, view, &uri, &mime, &name))
                } else {
                    // One link each; the share says the type they have in common.
                    let files: Vec<(String, String, Vec<u8>)> = std::iter::once((name.clone(), mime, bytes)).chain(more).collect();
                    let common = common_mime(files.iter().map(|(_, m, _)| m.as_str()));
                    let uris: Option<Vec<String>> = files.into_iter().map(|(n, m, b)| crate::droid::hand_out(&n, &m, b)).collect();
                    uris.is_some_and(|u| crate::droid::send_many_to(&t.id, &u, &common))
                };
                status(&w, if sent { String::new() } else { format!("Couldn't hand {name} to {}.", t.name) });
            });
        });
    }
    {
        let w = ui.as_weak();
        g.on_save(move || {
            let Some(offer) = OFFER.lock().unwrap().take() else { return };
            if let Some(u) = w.upgrade() {
                u.global::<FileApps>().set_offering(false);
            }
            let w = w.clone();
            std::thread::spawn(move || {
                let r = (|| -> Result<String, String> {
                    let dir = crate::droid::staging_dir().ok_or("Whisker's own folder can't be written to")?.join(&whisker_core::vault::random_secret()[..12]);
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    let path = dir.join(&offer.name);
                    std::fs::write(&path, &offer.bytes).map_err(|e| e.to_string())?;
                    let saved = crate::droid::publish(&path, &offer.mime);
                    let _ = std::fs::remove_dir(&dir);
                    saved.map(|s| s.shown)
                })();
                status(&w, match r {
                    Ok(shown) => format!("Saved to {shown} (not encrypted: other apps can read it)."),
                    Err(e) if e == "Not saved" => "Not saved.".to_owned(),
                    Err(e) => format!("Couldn't save: {e}"),
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        g.on_cancel(move || {
            OFFER.lock().unwrap().take();
            if let Some(u) = w.upgrade() {
                u.global::<FileApps>().set_offering(false);
            }
        });
    }
}

/// Offers the apps a file can go to: to open it (Whisker can't show it;
/// saving it is offered too), as a share, or instead of saving it (saving
/// is asked there). `allowed` are the packages ticked in Settings (empty:
/// any).
pub fn offer(ui: Weak<AppWindow>, allowed: Vec<String>, name: String, mime: String, bytes: Vec<u8>, how: How) {
    offer_all(ui, allowed, vec![(name, mime, bytes)], how);
}

/// Offers the apps several files can be shared to, all at once.
pub fn offer_many(ui: Weak<AppWindow>, allowed: Vec<String>, files: Vec<(String, String, Vec<u8>)>) {
    offer_all(ui, allowed, files, How::Share);
}

/// The type files have in common, for sharing them together: theirs if
/// all the same, "image/*" if all pictures, else any.
fn common_mime<'a>(mut mimes: impl Iterator<Item = &'a str>) -> String {
    let Some(first) = mimes.next() else { return "*/*".into() };
    let major = first.split('/').next().unwrap_or("*").to_owned();
    let (mut same, mut same_major) = (true, true);
    for m in mimes {
        same &= m == first;
        same_major &= m.split('/').next() == Some(major.as_str());
    }
    if same {
        first.to_owned()
    } else if same_major {
        format!("{major}/*")
    } else {
        "*/*".into()
    }
}

fn offer_all(ui: Weak<AppWindow>, allowed: Vec<String>, mut files: Vec<(String, String, Vec<u8>)>, how: How) {
    if files.is_empty() {
        return;
    }
    let count = files.len();
    let mime = if count > 1 { common_mime(files.iter().map(|(_, m, _)| m.as_str())) } else { files[0].1.clone() };
    let (name, first_mime, bytes) = files.remove(0);
    let more = files;
    let view = how == How::View;
    std::thread::spawn(move || {
        let mut targets = crate::droid::file_targets(view, &mime);
        // Nothing takes that type by name (application/octet-stream, say):
        // the apps that open anything.
        if targets.is_empty() && mime != "*/*" {
            targets = crate::droid::file_targets(view, "*/*");
        }
        if !allowed.is_empty() {
            targets.retain(|t| allowed.iter().any(|p| t.id.split('/').next() == Some(p.as_str())));
        }
        let icons: Vec<Option<Vec<u8>>> = targets.iter().map(|t| crate::droid::app_icon(&t.id, ICON_PX)).collect();
        let list: Vec<(String, String, Option<Vec<u8>>)> = targets.iter().zip(icons).map(|(t, i)| (t.id.clone(), t.name.clone(), i)).collect();
        let title = match how {
            How::View => format!("Open {name} with"),
            How::Share if count > 1 => format!("Send {count} files to"),
            How::Share => format!("Send {name} to"),
            How::Save => format!("Save {name} to the phone?"),
        };
        let note = match how {
            How::View => "Whisker can't show this file itself. The app you pick reads it straight from Whisker's memory: nothing is saved to the phone. \"Save to…\" keeps an unencrypted copy where you pick, which other apps can read.",
            How::Share => "The app you pick reads it straight from Whisker's memory: nothing is saved to the phone. It can keep its own copy.",
            How::Save => "A saved copy is not encrypted: other apps, and anyone who gets into the phone, can read it, and it stays after Whisker locks. To keep it off the phone's storage, send it to an app below instead (it reads it from Whisker's memory, and can keep its own copy).",
        };
        *OFFER.lock().unwrap() = Some(Offer { name, mime: first_mime, bytes, view, targets, more });
        let _ = ui.upgrade_in_event_loop(move |u| {
            let offered: Vec<AppChoice> = list
                .into_iter()
                .map(|(id, name, px)| AppChoice {
                    id: id.into(),
                    name: name.into(),
                    on: false,
                    icon: picture(px),
                })
                .collect();
            let g = u.global::<FileApps>();
            g.set_title(title.into());
            g.set_note(note.into());
            g.set_view(view);
            g.set_saving(how == How::Save);
            g.set_offered(ModelRc::new(VecModel::from(offered)));
            g.set_offering(true);
            u.set_status("".into());
        });
    });
}

/// Ends what's waiting when Whisker locks.
pub fn forget() {
    OFFER.lock().unwrap().take();
}
