#![recursion_limit = "256"]
//! Whisker's engine: accounts, vaults, moderation and server extensions.
//! Shared by the GUI and the headless agent daemon.

pub mod accounts;
pub mod addresses;
pub mod anoncat;
pub mod call_media;
pub mod calls;
pub mod avif;
pub mod circuit;
pub mod compliance;
pub mod devices;
pub mod events;
pub mod files;
pub mod link_preview;
pub mod media_fetch;
pub mod memfiles;
pub mod moves;
pub mod moderation;
pub mod mp4clean;
pub mod notices;
pub mod polls;
pub mod pq;
pub mod profile;
pub mod rooms;
pub mod signup;
pub mod safe_web;
pub mod secure;
pub mod sealed;
pub mod stores;
pub mod timeline;
pub mod tls;
pub mod twins;
pub mod stickers;
pub mod bookmarks;
pub mod synced;
pub mod unread;
pub mod update;
pub mod upload;
pub mod vault;
pub mod verify;
pub mod voice_mask;
pub mod url_text;

/// Bytes as lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}
pub mod html;
pub mod well_known;

/// The account's encryption machine. The SDK offers it only by a door
/// named for tests (not part of its promised surface), so it's reached
/// through here alone: an SDK update that changes it breaks one place.
pub(crate) async fn olm_machine(client: &matrix_sdk::Client) -> tokio::sync::RwLockReadGuard<'_, Option<matrix_sdk_base::crypto::OlmMachine>> {
    client.olm_machine_for_testing().await
}

/// An id, address or text cut short for a log line (`@nul…`), so a log
/// pasted into a bug report doesn't carry who, where or what in full.
pub fn short(s: impl std::fmt::Display) -> String {
    let s = s.to_string();
    match s.char_indices().nth(6) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

/// What Whisker's web and Matrix requests say they come from: a common
/// browser (Firefox's long-term release on Windows), nothing about this app.
/// One place, so it can be kept current.
pub const BROWSER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0";

/// What the process remembers about rooms, people and keys outside the
/// accounts themselves, forgotten: called when the last vault is locked,
/// so nothing a locked (or hidden) vault's accounts did stays in memory.
pub fn forget_run_state() {
    secure::forget_all();
    timeline::forget_all();
    stickers::forget_all();
    anoncat::forget_all();
    unread::forget_all();
}

pub use accounts::{AccountManager, AccountSummary, LoginRequest, SignupAnswer, SignupAsk, SignupStep, VaultId};
pub use events::ClientEvent;
pub use matrix_sdk;
pub use moderation::ModAction;
pub use profile::{AccountId, AccountKind};

/// Keeps secrets in memory out of crash files: no core dump is written
/// (it would hold vault keys and access tokens), and on Linux other
/// programs of the same user can't attach to Whisker or read its memory.
/// On Windows a crash isn't reported (Windows Error Reporting keeps a copy
/// of the program's memory to send to Microsoft), and any report made
/// anyway leaves out the memory where messages and keys are.
/// Called first thing at startup.
pub fn harden_process() {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode};
        use windows_sys::Win32::System::ErrorReporting::{WER_FAULT_REPORTING_FLAG_NOHEAP, WerAddExcludedApplication, WerSetFlags};
        // SAFETY: plain calls about this process; the name is NUL-terminated
        // and outlives the call.
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
            if WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP) != 0 {
                tracing::warn!("couldn't keep memory out of crash reports");
            }
            if let Some(name) = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_owned())) {
                let wide: Vec<u16> = name.encode_wide().chain(Some(0)).collect();
                if WerAddExcludedApplication(wide.as_ptr(), 0) != 0 {
                    tracing::warn!("couldn't turn off crash reports");
                }
            }
        }
    }
    #[cfg(unix)]
    {
        let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: plain system calls on this process, with valid arguments.
        unsafe {
            if libc::setrlimit(libc::RLIMIT_CORE, &none) != 0 {
                tracing::warn!("couldn't turn off core dumps");
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
                tracing::warn!("couldn't mark the process as not dumpable");
            }
        }
    }
}

/// A command for one of the tools Whisker runs (ffmpeg, ffprobe). On
/// Windows no console window flashes up for it; there, the ones installed
/// with Whisker (next to it) are found first.
pub fn tool(name: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(name);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}
