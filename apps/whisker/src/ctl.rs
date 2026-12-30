//! `Ctl`'s methods by area (the struct and its core helpers are in lib.rs).

mod pictures;
mod vaults;
mod room_list;
mod timeline;
mod rooms;
mod explore;
mod verify;
mod room_info;
mod sending;
pub(crate) use sending::OnScreen;
mod actions;
mod sharing;
mod media;
mod profiles;
mod prefs;
mod composing;
mod prefs_more;
mod threads;
mod accounts;
pub(crate) use accounts::apply_style;
mod events;
