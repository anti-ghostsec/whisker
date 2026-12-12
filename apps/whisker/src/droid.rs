//! What Whisker asks of Android itself, through its Java side (JNI): access
//! to the phone's files, and the certificate authorities the user added to
//! the phone.
//!
//! Whisker's Java code is the helper in its copy of Slint's Android backend
//! (vendor/i-slint-backend-android-activity). Besides its own list of the
//! phone's folders ([`crate::picker`]), Whisker can ask another app for
//! files ([`pick_from_apps`]) and hand files to apps from memory
//! ([`hand_out`]), so a file going between Whisker and another app (Enclave,
//! say) never sits unencrypted in the phone's storage.

use jni::JNIEnv;
use jni::objects::{JObject, JObjectArray, JString, JValue};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

type R<T> = jni::errors::Result<T>;

/// The running activity. Replaced each time Android starts one (it may
/// close the activity and open another in the same process): kept from the
/// first one only, it went dead, so screenshots stayed blanked and
/// Whisker's own folder couldn't be found until Whisker was restarted.
static APP: RwLock<Option<slint::android::AndroidApp>> = RwLock::new(None);

fn app() -> Option<slint::android::AndroidApp> {
    APP.read().unwrap().clone()
}

/// Lets screenshots, screen recording and the recent-apps picture show
/// Whisker, or blanks them (Android's secure window).
pub fn allow_screenshots(allowed: bool) {
    use slint::android::android_activity::WindowManagerFlags;
    // A test build for the emulator (built with WHISKER_ALLOW_SCREENSHOTS
    // set) is always seen, so it can be checked from screenshots. Never set
    // for a release.
    let allowed = allowed || option_env!("WHISKER_ALLOW_SCREENSHOTS").is_some();
    // Only when it changes (settings are applied whole on every change).
    // 0: not set yet, 1: allowed, 2: hidden.
    static SET: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    if SET.swap(if allowed { 1 } else { 2 }, std::sync::atomic::Ordering::Relaxed) == if allowed { 1 } else { 2 } {
        return;
    }
    let Some(app) = app() else { return };
    // From a thread of its own: setting the flags waits for a lock the
    // window's thread holds while it runs what was queued for it, and
    // settings are applied from there, so it would wait for itself.
    std::thread::spawn(move || {
        let secure = WindowManagerFlags::SECURE;
        if allowed { app.set_window_flags(WindowManagerFlags::empty(), secure) } else { app.set_window_flags(secure, WindowManagerFlags::empty()) }
    });
}

/// Remembers the running app, for the calls below.
pub fn set_app(app: &slint::android::AndroidApp) {
    *APP.write().unwrap() = Some(app.clone());
}

fn with_env<T>(f: impl FnOnce(&mut JNIEnv, &JObject) -> R<T>) -> Option<T> {
    let app = app()?;
    // SAFETY: both pointers come from the running activity and stay valid
    // while it runs; the activity is a global ref we don't own, and a plain
    // JObject never deletes it.
    let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) }.ok()?;
    let mut env = vm.attach_current_thread().ok()?;
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let r = env.with_local_frame(64, |env| f(env, &activity));
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    r.map_err(|e| tracing::warn!("android call failed: {e}")).ok()
}

/// The Android version's API level (0 if it can't be read).
pub fn sdk() -> i32 {
    with_env(|env, _| env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?.i()).unwrap_or(0)
}

/// A small picture of a photo or video file, made by Android (Android 10
/// and later): (width, height, RGBA). It reads HEIC and videos too, and
/// uses the thumbnail a camera stored in the file when there is one.
pub fn thumbnail(path: &Path, video: bool, px: i32) -> Option<(u32, u32, Vec<u8>)> {
    if sdk() < 29 {
        return None;
    }
    with_env(|env, _| {
        let text = env.new_string(path.to_string_lossy())?;
        let file = env.new_object("java/io/File", "(Ljava/lang/String;)V", &[JValue::Object(&text)])?;
        let size = env.new_object("android/util/Size", "(II)V", &[JValue::Int(px), JValue::Int(px)])?;
        let none = JObject::null();
        let method = if video { "createVideoThumbnail" } else { "createImageThumbnail" };
        let bitmap = env
            .call_static_method(
                "android/media/ThumbnailUtils",
                method,
                "(Ljava/io/File;Landroid/util/Size;Landroid/os/CancellationSignal;)Landroid/graphics/Bitmap;",
                &[JValue::Object(&file), JValue::Object(&size), JValue::Object(&none)],
            )?
            .l()?;
        if bitmap.is_null() {
            return Ok(None);
        }
        let w = env.call_method(&bitmap, "getWidth", "()I", &[])?.i()?;
        let h = env.call_method(&bitmap, "getHeight", "()I", &[])?.i()?;
        if w <= 0 || h <= 0 || w > 2048 || h > 2048 {
            env.call_method(&bitmap, "recycle", "()V", &[])?;
            return Ok(None);
        }
        let pixels = env.new_int_array(w * h)?;
        env.call_method(&bitmap, "getPixels", "([IIIIIII)V", &[JValue::Object(&pixels), JValue::Int(0), JValue::Int(w), JValue::Int(0), JValue::Int(0), JValue::Int(w), JValue::Int(h)])?;
        let mut argb = vec![0i32; (w * h) as usize];
        env.get_int_array_region(&pixels, 0, &mut argb)?;
        env.call_method(&bitmap, "recycle", "()V", &[])?;
        // Android's colours are 0xAARRGGBB.
        let rgba = argb.iter().flat_map(|&v| {
            let v = v as u32;
            [(v >> 16) as u8, (v >> 8) as u8, v as u8, (v >> 24) as u8]
        });
        Ok(Some((w as u32, h as u32, rgba.collect())))
    })
    .flatten()
}

/// The phone's shared storage, as Android reports it: not always
/// `/storage/emulated/0` (a work profile or Samsung's Secure Folder is
/// another user, with its own number).
pub fn storage_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        with_env(|env, _| {
            let dir = env.call_static_method("android/os/Environment", "getExternalStorageDirectory", "()Ljava/io/File;", &[])?.l()?;
            let path = env.call_method(&dir, "getAbsolutePath", "()Ljava/lang/String;", &[])?.l()?;
            string(env, path)
        })
        .flatten()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/storage/emulated/0"))
    })
    .clone()
}

/// The permissions that let Whisker see the phone's photos, videos and
/// music (Android 13 split them by kind), and on Android 10 and older
/// write to its Download folder.
fn media_permissions() -> &'static [&'static str] {
    match sdk() {
        33.. => &["android.permission.READ_MEDIA_IMAGES", "android.permission.READ_MEDIA_VIDEO", "android.permission.READ_MEDIA_AUDIO"],
        30..=32 => &["android.permission.READ_EXTERNAL_STORAGE"],
        _ => &["android.permission.READ_EXTERNAL_STORAGE", "android.permission.WRITE_EXTERNAL_STORAGE"],
    }
}

/// Whether Whisker may read the phone's photos, videos and music.
pub fn has_media_access() -> bool {
    has_all_files()
        || with_env(|env, activity| {
            for p in media_permissions() {
                let name = env.new_string(p)?;
                let r = env.call_method(activity, "checkSelfPermission", "(Ljava/lang/String;)I", &[JValue::Object(&name)])?.i()?;
                if r != 0 {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .unwrap_or(false)
}

/// Asks the user (Android's own question) to let Whisker read the phone's
/// photos, videos and music, unless it may already.
pub fn request_media_access() {
    if has_media_access() {
        return;
    }
    with_env(|env, activity| {
        let perms = media_permissions();
        let array: JObjectArray = env.new_object_array(perms.len() as i32, "java/lang/String", JObject::null())?;
        for (i, p) in perms.iter().enumerate() {
            let s = env.new_string(p)?;
            env.set_object_array_element(&array, i as i32, s)?;
        }
        env.call_method(activity, "requestPermissions", "([Ljava/lang/String;I)V", &[JValue::Object(&array), JValue::Int(7)])?;
        Ok(())
    });
}

/// Whether Whisker may use the microphone (for voice messages).
pub fn has_mic() -> bool {
    with_env(|env, activity| {
        let name = env.new_string("android.permission.RECORD_AUDIO")?;
        Ok(env.call_method(activity, "checkSelfPermission", "(Ljava/lang/String;)I", &[JValue::Object(&name)])?.i()? == 0)
    })
    .unwrap_or(false)
}

/// Asks the user (Android's own question) to let Whisker use the microphone.
pub fn request_mic() {
    with_env(|env, activity| {
        let array: JObjectArray = env.new_object_array(1, "java/lang/String", JObject::null())?;
        let s = env.new_string("android.permission.RECORD_AUDIO")?;
        env.set_object_array_element(&array, 0, s)?;
        env.call_method(activity, "requestPermissions", "([Ljava/lang/String;I)V", &[JValue::Object(&array), JValue::Int(8)])?;
        Ok(())
    });
}

/// Puts Whisker in the background, as Home does (Back with nothing open):
/// it keeps running and stays unlocked, where closing it would lock it.
pub fn to_background() {
    with_env(|env, activity| {
        env.call_method(activity, "moveTaskToBack", "(Z)Z", &[JValue::Bool(1)])?;
        Ok(())
    });
}

/// Whether the user let Whisker see every file (Android 11 and later):
/// documents and key files too, not just photos, videos and music.
/// Opens a web (or mailto:) link in the app the phone picks for it: the
/// browser. False if nothing could take it.
pub fn open_url(url: &str) -> bool {
    with_env(|env, activity| {
        let text = env.new_string(url)?;
        let uri = env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&text)])?.l()?;
        let action = env.new_string("android.intent.action.VIEW")?;
        let intent = env.new_object("android/content/Intent", "(Ljava/lang/String;Landroid/net/Uri;)V", &[JValue::Object(&action), JValue::Object(&uri)])?;
        // Only an app that's meant to be opened from outside (a browser),
        // never one that just happens to say it can view links.
        let category = env.new_string("android.intent.category.BROWSABLE")?;
        env.call_method(&intent, "addCategory", "(Ljava/lang/String;)Landroid/content/Intent;", &[JValue::Object(&category)])?;
        env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
        Ok(())
    })
    .is_some()
}

pub fn has_all_files() -> bool {
    sdk() >= 30 && with_env(|env, _| env.call_static_method("android/os/Environment", "isExternalStorageManager", "()Z", &[])?.z()).unwrap_or(false)
}

/// Opens Android's settings page where the user can let Whisker see every file.
pub fn ask_all_files() {
    with_env(|env, activity| {
        let pkg = env.call_method(activity, "getPackageName", "()Ljava/lang/String;", &[])?.l()?;
        let pkg = string(env, pkg)?.unwrap_or_default();
        let uri_text = env.new_string(format!("package:{pkg}"))?;
        let uri = env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&uri_text)])?.l()?;
        let action = env.new_string("android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION")?;
        let intent = env.new_object("android/content/Intent", "(Ljava/lang/String;Landroid/net/Uri;)V", &[JValue::Object(&action), JValue::Object(&uri)])?;
        env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
        Ok(())
    });
}

/// The certificate authorities the user added to the phone themself
/// (Settings → Security → Encryption & credentials), as DER bytes.
pub fn user_certificates() -> Vec<Vec<u8>> {
    with_env(|env, _| {
        let kind = env.new_string("AndroidCAStore")?;
        let store = env.call_static_method("java/security/KeyStore", "getInstance", "(Ljava/lang/String;)Ljava/security/KeyStore;", &[JValue::Object(&kind)])?.l()?;
        let null = JObject::null();
        env.call_method(&store, "load", "(Ljava/security/KeyStore$LoadStoreParameter;)V", &[JValue::Object(&null)])?;
        let aliases = env.call_method(&store, "aliases", "()Ljava/util/Enumeration;", &[])?.l()?;
        let mut out = Vec::new();
        while env.call_method(&aliases, "hasMoreElements", "()Z", &[])?.z()? {
            let a = env.call_method(&aliases, "nextElement", "()Ljava/lang/Object;", &[])?.l()?;
            let Some(alias) = string(env, a)? else { continue };
            // "system:…" are the phone's built-in ones; Whisker has its own list.
            if !alias.starts_with("user:") {
                continue;
            }
            let name = env.new_string(&alias)?;
            let cert = env.call_method(&store, "getCertificate", "(Ljava/lang/String;)Ljava/security/cert/Certificate;", &[JValue::Object(&name)])?.l()?;
            if cert.is_null() {
                continue;
            }
            let der = env.call_method(&cert, "getEncoded", "()[B", &[])?.l()?;
            out.push(env.convert_byte_array(jni::objects::JByteArray::from(der))?);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// A file saved to the phone's Download/Whisker folder.
pub struct Saved {
    /// Where to find it, for people ("Download/Whisker/a.jpg").
    pub shown: String,
    /// Android's address for it (Android 10 and later), for installing.
    uri: Option<String>,
}

/// Saves a file Whisker wrote to its own folder (`staged`) where the user
/// says: Android's own "save to" screen asks, with its name filled in.
/// Nothing goes to a folder of Whisker's own. Err("Not saved") when they
/// cancel. `staged` is removed either way.
pub fn publish(staged: &Path, mime: &str) -> Result<Saved, String> {
    let name = staged.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let r = (|| -> Result<Saved, String> {
        let uri = ask_place(Some(&name), &store_mime(&name, mime)).ok_or("Not saved")?;
        write_to(staged, &uri)?;
        let shown = place_name(&uri).unwrap_or(name);
        Ok(Saved { shown, uri: Some(uri) })
    })();
    let _ = std::fs::remove_file(staged);
    r
}

/// Asks for a folder to save several files in: its address, or None when
/// cancelled. [`release_place`] once done.
pub fn ask_folder() -> Option<String> {
    ask_place(None, "")
}

/// Saves `staged` as a new file in the folder `tree` (from [`ask_folder`]):
/// the name it got. `staged` is removed either way.
pub fn publish_into(tree: &str, staged: &Path, mime: &str) -> Result<String, String> {
    let name = staged.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let r = (|| -> Result<String, String> {
        let uri = with_env(|env, activity| {
            let class = helper(env, activity, "SlintAndroidJavaHelper")?;
            let (t, n, m) = (env.new_string(tree)?, env.new_string(&name)?, env.new_string(store_mime(&name, mime))?);
            let made = env
                .call_static_method(&class, "createIn", "(Landroid/app/Activity;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;", &[JValue::Object(activity), JValue::Object(&t), JValue::Object(&n), JValue::Object(&m)])?
                .l()?;
            string(env, made)
        })
        .flatten()
        .ok_or("couldn't make the file in that folder")?;
        write_to(staged, &uri)?;
        Ok(place_name(&uri).unwrap_or(name))
    })();
    let _ = std::fs::remove_file(staged);
    r
}

/// The name people know a picked folder (or file) by.
pub fn place_name(uri: &str) -> Option<String> {
    with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let u = env.new_string(uri)?;
        let name = env.call_static_method(&class, "placeName", "(Landroid/app/Activity;Ljava/lang/String;)Ljava/lang/String;", &[JValue::Object(activity), JValue::Object(&u)])?.l()?;
        string(env, name)
    })
    .flatten()
}

/// Lets go of the right to write to a folder from [`ask_folder`].
pub fn release_place(uri: &str) {
    with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let u = env.new_string(uri)?;
        env.call_static_method(&class, "releasePlace", "(Landroid/app/Activity;Ljava/lang/String;)V", &[JValue::Object(activity), JValue::Object(&u)])?;
        Ok(())
    });
}

/// Android's "save to" screen: for one file named `name`, or (None) a
/// folder. Blocks until answered.
fn ask_place(name: Option<&str>, mime: &str) -> Option<String> {
    with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let n = match name {
            Some(n) => env.new_string(n)?.into(),
            None => JObject::null(),
        };
        let m = env.new_string(mime)?;
        env.call_static_method(&class, "saveAs", "(Landroid/app/Activity;Ljava/lang/String;Ljava/lang/String;)V", &[JValue::Object(activity), JValue::Object(&n), JValue::Object(&m)])?;
        let place = env.call_static_method(&class, "awaitSaveAs", "()Ljava/lang/String;", &[])?.l()?;
        string(env, place)
    })
    .flatten()
}

/// Copies `staged` into the document at `uri`; the document is removed if
/// that fails.
fn write_to(staged: &Path, uri: &str) -> Result<(), String> {
    let fd = with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let u = env.new_string(uri)?;
        Ok(env.call_static_method(&class, "openToWrite", "(Landroid/app/Activity;Ljava/lang/String;)I", &[JValue::Object(activity), JValue::Object(&u)])?.i()?)
    })
    .filter(|fd| *fd >= 0);
    let copied = match fd {
        Some(fd) => {
            use std::os::fd::FromRawFd;
            // SAFETY: the descriptor was just detached from Java for us to own.
            let mut out = unsafe { std::fs::File::from_raw_fd(fd) };
            std::fs::File::open(staged).and_then(|mut src| std::io::copy(&mut src, &mut out)).and_then(|_| out.sync_all()).map_err(|e| format!("couldn't write it: {e}"))
        }
        None => Err("couldn't open the place picked to write it".to_owned()),
    };
    if copied.is_err() {
        with_env(|env, activity| {
            let class = helper(env, activity, "SlintAndroidJavaHelper")?;
            let u = env.new_string(uri)?;
            env.call_static_method(&class, "deleteDocument", "(Landroid/app/Activity;Ljava/lang/String;)V", &[JValue::Object(activity), JValue::Object(&u)])?;
            Ok(())
        });
    }
    copied
}

/// Moves a file Whisker wrote to its own folder (`staged`) into the phone's
/// Download/Whisker folder, keeping its name (or "name (2)" when taken).
/// Only for Whisker's own updates: everything else asks where ([`publish`]).
///
/// Android 10 and later take it through their media store, which needs no
/// permission and finds the right folder wherever the storage is (Secure
/// Folder, work profiles); older Android gets it written there directly.
pub fn publish_to_downloads(staged: &Path, mime: &str) -> Result<Saved, String> {
    let name = staged.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let r = (|| -> Result<Saved, String> {
        if sdk() >= 29
            && let Some((uri, fd)) = media_store_new(&name, &store_mime(&name, mime))
        {
            use std::os::fd::FromRawFd;
            // SAFETY: the descriptor was just detached from Java for us to own.
            let mut out = unsafe { std::fs::File::from_raw_fd(fd) };
            let copied = std::fs::File::open(staged).and_then(|mut src| std::io::copy(&mut src, &mut out)).and_then(|_| out.sync_all());
            drop(out);
            return match copied {
                Ok(()) => {
                    let shown = media_store_name(&uri).unwrap_or(name);
                    Ok(Saved { shown: format!("Download/Whisker/{shown}"), uri: Some(uri) })
                }
                Err(e) => {
                    media_store_delete(&uri);
                    Err(format!("couldn't write it: {e}"))
                }
            };
        }
        let dest = download_path(&name).ok_or("the phone's Download folder can't be written to (allow Whisker to see the phone's files)")?;
        std::fs::copy(staged, &dest).map_err(|e| format!("couldn't write it: {e}"))?;
        let shown = dest.strip_prefix(storage_root()).map(|p| p.display().to_string()).unwrap_or_else(|_| dest.display().to_string());
        Ok(Saved { shown, uri: None })
    })();
    let _ = std::fs::remove_file(staged);
    r
}

/// A free name for `name` in Download/Whisker ("a.mp4", else "a (2).mp4"…),
/// or `None` when that folder can't be made.
fn download_path(name: &str) -> Option<PathBuf> {
    let dir = storage_root().join("Download").join("Whisker");
    std::fs::create_dir_all(&dir).ok()?;
    let (stem, ext) = match name.rsplit_once('.') {
        Some((a, b)) if !a.is_empty() => (a.to_owned(), format!(".{b}")),
        _ => (name.to_owned(), String::new()),
    };
    (1..1000).map(|n| if n == 1 { dir.join(name) } else { dir.join(format!("{stem} ({n}){ext}")) }).find(|p| !p.exists())
}

/// The type to give the media store for `name`. It adds the extension it
/// knows for the type when the name has another one (a comic sent as
/// `application/x-cbr` but named `.cbz` was saved as "a.cbz.cbr"), so the
/// name's own extension decides: its type if Android knows one, else a
/// plain binary type, which gets nothing added.
fn store_mime(name: &str, mime: &str) -> String {
    let Some(ext) = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).filter(|e| !e.is_empty()) else { return mime.to_owned() };
    let lookup = |method: &str, arg: &str| -> Option<String> {
        with_env(|env, _| {
            let map = env.call_static_method("android/webkit/MimeTypeMap", "getSingleton", "()Landroid/webkit/MimeTypeMap;", &[])?.l()?;
            let a = env.new_string(arg)?;
            let r = env.call_method(&map, method, "(Ljava/lang/String;)Ljava/lang/String;", &[JValue::Object(&a)])?.l()?;
            string(env, r)
        })
        .flatten()
    };
    if lookup("getExtensionFromMimeType", mime).is_some_and(|e| e.eq_ignore_ascii_case(&ext)) {
        return mime.to_owned();
    }
    lookup("getMimeTypeFromExtension", &ext).unwrap_or_else(|| "application/octet-stream".to_owned())
}

/// A new, empty file in the media store's Download/Whisker: its address
/// and a descriptor to write it through.
fn media_store_new(name: &str, mime: &str) -> Option<(String, i32)> {
    with_env(|env, activity| {
        let resolver = env.call_method(activity, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
        let values = env.new_object("android/content/ContentValues", "()V", &[])?;
        for (k, v) in [("_display_name", name), ("mime_type", mime), ("relative_path", "Download/Whisker")] {
            let (k, v) = (env.new_string(k)?, env.new_string(v)?);
            env.call_method(&values, "put", "(Ljava/lang/String;Ljava/lang/String;)V", &[JValue::Object(&k), JValue::Object(&v)])?;
        }
        let downloads = env.get_static_field("android/provider/MediaStore$Downloads", "EXTERNAL_CONTENT_URI", "Landroid/net/Uri;")?.l()?;
        let uri = env.call_method(&resolver, "insert", "(Landroid/net/Uri;Landroid/content/ContentValues;)Landroid/net/Uri;", &[JValue::Object(&downloads), JValue::Object(&values)])?.l()?;
        if uri.is_null() {
            return Ok(None);
        }
        let text = env.call_method(&uri, "toString", "()Ljava/lang/String;", &[])?.l()?;
        let Some(text) = string(env, text)? else { return Ok(None) };
        let mode = env.new_string("w")?;
        let opened = env
            .call_method(&resolver, "openFileDescriptor", "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;", &[JValue::Object(&uri), JValue::Object(&mode)])
            .and_then(|v| v.l());
        let pfd = match opened {
            Ok(p) if !p.is_null() => p,
            _ => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                let null = JObject::null();
                let _ = env.call_method(&resolver, "delete", "(Landroid/net/Uri;Ljava/lang/String;[Ljava/lang/String;)I", &[JValue::Object(&uri), JValue::Object(&null), JValue::Object(&null)]);
                return Ok(None);
            }
        };
        let fd = env.call_method(&pfd, "detachFd", "()I", &[])?.i()?;
        Ok(Some((text, fd)))
    })
    .flatten()
}

/// The name the media store gave a file (it adds " (1)" when one is taken).
fn media_store_name(uri: &str) -> Option<String> {
    with_env(|env, activity| {
        let resolver = env.call_method(activity, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
        let text = env.new_string(uri)?;
        let uri = env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&text)])?.l()?;
        let column = env.new_string("_display_name")?;
        let columns = env.new_object_array(1, "java/lang/String", &column)?;
        let null = JObject::null();
        let cursor = env
            .call_method(
                &resolver,
                "query",
                "(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;",
                &[JValue::Object(&uri), JValue::Object(&columns), JValue::Object(&null), JValue::Object(&null), JValue::Object(&null)],
            )?
            .l()?;
        if cursor.is_null() {
            return Ok(None);
        }
        let name = if env.call_method(&cursor, "moveToFirst", "()Z", &[])?.z()? {
            let s = env.call_method(&cursor, "getString", "(I)Ljava/lang/String;", &[JValue::Int(0)])?.l()?;
            string(env, s)?
        } else {
            None
        };
        env.call_method(&cursor, "close", "()V", &[])?;
        Ok(name)
    })
    .flatten()
}

fn media_store_delete(uri: &str) {
    with_env(|env, activity| {
        let resolver = env.call_method(activity, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
        let text = env.new_string(uri)?;
        let uri = env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&text)])?.l()?;
        let null = JObject::null();
        env.call_method(&resolver, "delete", "(Landroid/net/Uri;Ljava/lang/String;[Ljava/lang/String;)I", &[JValue::Object(&uri), JValue::Object(&null), JValue::Object(&null)])?;
        Ok(())
    });
}

/// Hands a saved APK (a Whisker update, already checked) to Android's
/// installer, which asks before it installs anything.
pub fn install(file: &Saved) -> bool {
    with_env(|env, activity| {
        let Some(u) = &file.uri else { return Ok(false) };
        let text = env.new_string(u)?;
        let uri = env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&text)])?.l()?;
        let action = env.new_string("android.intent.action.VIEW")?;
        let intent = env.new_object("android/content/Intent", "(Ljava/lang/String;)V", &[JValue::Object(&action)])?;
        let kind = env.new_string("application/vnd.android.package-archive")?;
        env.call_method(&intent, "setDataAndType", "(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;", &[JValue::Object(&uri), JValue::Object(&kind)])?;
        // Lets the installer read it (1), in a task of its own (0x10000000).
        env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(1 | 0x1000_0000)])?;
        env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
        Ok(true)
    })
    .unwrap_or(false)
}

/// Where files being saved are written first (Whisker's own folder).
pub fn staging_dir() -> Option<PathBuf> {
    let dir = app()?.internal_data_path()?.join("saving");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn string(env: &mut JNIEnv, o: JObject) -> R<Option<String>> {
    if o.is_null() {
        return Ok(None);
    }
    let s = JString::from(o);
    Ok(Some(env.get_string(&s)?.into()))
}


/// A class of Whisker's Java helper. Looked up through the activity's class
/// loader: a thread Rust started only sees Android's own classes otherwise.
fn helper<'a>(env: &mut JNIEnv<'a>, activity: &JObject, name: &str) -> R<jni::objects::JClass<'a>> {
    let loader = env.call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
    let name = env.new_string(format!("dev.slint.android.{name}"))?;
    let class = env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?.l()?;
    Ok(class.into())
}

/// Files picked from another app, by the path Whisker sees each at (kept in
/// `whisker_core::memfiles`).
static PICKED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Asks another app for files (Android lists those that can give one:
/// Files, a gallery, Enclave…). Blocks until the user is done; empty when
/// they cancel.
///
/// Each file is read into memory, never written to the phone's storage. It
/// gets a path of its own name in Whisker's folder that doesn't exist on
/// disk: what sends or reads picked files by path finds it in memory (see
/// `whisker_core::memfiles`). [`release_picked`] lets it go.
pub fn pick_from_apps(title: &str, multi: bool, mimes: &[&str], target: &str) -> Vec<PathBuf> {
    let got = with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let title = env.new_string(title)?;
        let target = env.new_string(target)?;
        let kinds = env.new_object_array(mimes.len() as i32, "java/lang/String", JObject::null())?;
        for (i, m) in mimes.iter().enumerate() {
            let m = env.new_string(m)?;
            env.set_object_array_element(&kinds, i as i32, m)?;
        }
        env.call_static_method(
            &class,
            "pickFromApps",
            "(Landroid/app/Activity;Ljava/lang/String;Z[Ljava/lang/String;Ljava/lang/String;)V",
            &[JValue::Object(activity), JValue::Object(&title), JValue::Bool(multi.into()), JValue::Object(&kinds), JValue::Object(&target)],
        )?;
        let answer = env.call_static_method(&class, "awaitPicked", "()[Ljava/lang/Object;", &[])?.l()?;
        let answer = JObjectArray::from(answer);
        let fds = jni::objects::JIntArray::from(env.get_object_array_element(&answer, 0)?);
        let names = JObjectArray::from(env.get_object_array_element(&answer, 1)?);
        let n = env.get_array_length(&fds)? as usize;
        let mut raw = vec![0i32; n];
        env.get_int_array_region(&fds, 0, &mut raw)?;
        let mut out = Vec::with_capacity(n);
        for (i, fd) in raw.into_iter().enumerate() {
            let name = env.get_object_array_element(&names, i as i32)?;
            out.push((fd, string(env, name)?.unwrap_or_else(|| "file".into())));
        }
        Ok(out)
    })
    .unwrap_or_default();
    keep_in_memory(got)
}

/// Reads open descriptors (now ours) into memory under paths named after
/// them, as [`pick_from_apps`] hands back; [`release_picked`] lets them go.
pub fn keep_in_memory(got: Vec<(i32, String)>) -> Vec<PathBuf> {
    let dir = app().and_then(|a| a.internal_data_path()).map(|d| d.join("picked").join(&whisker_core::vault::random_secret()[..12]));
    let mut out: Vec<PathBuf> = Vec::new();
    for (fd, name) in got {
        use std::io::Read;
        use std::os::fd::FromRawFd;
        // SAFETY: the descriptor was detached from Java for us to own.
        let mut src = unsafe { std::fs::File::from_raw_fd(fd) };
        let Some(dir) = &dir else { continue };
        let mut data = Vec::new();
        if let Err(e) = src.read_to_end(&mut data) {
            tracing::warn!("couldn't read a picked file: {e}");
            continue;
        }
        let name = name.replace(['/', '\\', '\0'], "_");
        let name = if name.trim().is_empty() { "file".to_owned() } else { name };
        let (stem, ext) = match name.rsplit_once('.') {
            Some((a, b)) if !a.is_empty() => (a.to_owned(), format!(".{b}")),
            _ => (name.clone(), String::new()),
        };
        let Some(path) = (1..1000).map(|n| if n == 1 { dir.join(&name) } else { dir.join(format!("{stem} ({n}){ext}")) }).find(|p| !out.contains(p)) else { continue };
        whisker_core::memfiles::insert(path.clone(), data);
        PICKED.lock().unwrap().push(path.clone());
        out.push(path);
    }
    out
}

/// Frees what [`pick_from_apps`] kept for these paths (any others are
/// left alone).
pub fn release_picked<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) {
    let mut picked = PICKED.lock().unwrap();
    for p in paths {
        if let Some(i) = picked.iter().position(|q| q == p) {
            whisker_core::memfiles::remove(&picked.remove(i));
        }
    }
}

/// Frees every file [`pick_from_apps`] kept (when Whisker locks).
pub fn release_all_picked() {
    let all: Vec<PathBuf> = std::mem::take(&mut *PICKED.lock().unwrap());
    for p in all {
        whisker_core::memfiles::remove(&p);
    }
}

/// Clears what an earlier version (and run) left in Whisker's folder.
pub fn clear_picked() {
    if let Some(d) = app().and_then(|a| a.internal_data_path()) {
        let _ = std::fs::remove_dir_all(d.join("picked"));
    }
}

/// Files handed to other apps, read from here as they read them: the
/// link's token, its bytes and when it was made.
static HANDED: std::sync::Mutex<Vec<(String, Vec<u8>, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());
/// How long a link to a handed-out file works.
const HANDED_FOR: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// A link (content://) another app can read `data` through, from memory.
/// It works until Whisker locks, or for half an hour.
pub fn hand_out(name: &str, mime: &str, data: Vec<u8>) -> Option<String> {
    end_handed(false);
    let token = whisker_core::vault::random_secret()[..24].to_owned();
    let mut handed = HANDED.lock().unwrap();
    handed.push((token.clone(), data, std::time::Instant::now()));
    let (_, bytes, _) = handed.last().unwrap();
    let (ptr, len) = (bytes.as_ptr(), bytes.len());
    let uri = with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper$Files")?;
        // SAFETY: the bytes stay where they are until `end_handed` has
        // ended the link, after which Java never reads them.
        let buf = unsafe { env.new_direct_byte_buffer(ptr.cast_mut(), len.max(1)) }?;
        let (t, n, m) = (env.new_string(&token)?, env.new_string(name)?, env.new_string(mime)?);
        let uri = env
            .call_static_method(
                &class,
                "add",
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/nio/ByteBuffer;)Ljava/lang/String;",
                &[JValue::Object(activity), JValue::Object(&t), JValue::Object(&n), JValue::Object(&m), JValue::Object(&buf)],
            )?
            .l()?;
        string(env, uri)
    })
    .flatten();
    if uri.is_none() {
        handed.pop();
    }
    uri
}

/// Ends the links to handed-out files (`all`, else only those older than
/// half an hour) and frees their memory.
pub fn end_handed(all: bool) {
    let mut handed = HANDED.lock().unwrap();
    let ending: Vec<String> = handed.iter().filter(|(_, _, at)| all || at.elapsed() > HANDED_FOR).map(|(t, _, _)| t.clone()).collect();
    if ending.is_empty() {
        return;
    }
    let ended = with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper$Files")?;
        for t in &ending {
            let t = env.new_string(t)?;
            env.call_static_method(&class, "end", "(Ljava/lang/String;)V", &[JValue::Object(&t)])?;
        }
        Ok(())
    });
    // Freed only once Java has let go of them; if it couldn't be told, the
    // memory is kept rather than risk it being read after it's freed.
    if ended.is_some() {
        handed.retain(|(t, _, _)| !ending.contains(t));
    }
}

/// An app a file can go to: "package/activity" and its name.
#[derive(Clone, Debug)]
pub struct Target {
    pub id: String,
    pub name: String,
}

fn lines(env: &mut JNIEnv, arr: JObject) -> R<Vec<(String, String)>> {
    if arr.is_null() {
        return Ok(Vec::new());
    }
    let arr = JObjectArray::from(arr);
    let n = env.get_array_length(&arr)?;
    let mut out = Vec::new();
    for i in 0..n {
        let s = env.get_object_array_element(&arr, i)?;
        if let Some(s) = string(env, s)?
            && let Some((a, b)) = s.split_once('\n')
        {
            out.push((a.to_owned(), b.to_owned()));
        }
    }
    Ok(out)
}

/// The apps (never people or chats) that can take a file of type `mime`:
/// to open it (`view`), or as a share.
pub fn file_targets(view: bool, mime: &str) -> Vec<Target> {
    with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let m = env.new_string(mime)?;
        let arr = env.call_static_method(&class, "fileTargets", "(Landroid/app/Activity;ZLjava/lang/String;)[Ljava/lang/String;", &[JValue::Object(activity), JValue::Bool(view.into()), JValue::Object(&m)])?.l()?;
        lines(env, arr)
    })
    .unwrap_or_default()
    .into_iter()
    .map(|(id, name)| Target { id, name })
    .collect()
}

/// The apps files can be picked from (Enclave, a gallery, Files…), by name.
pub fn pick_sources() -> Vec<Target> {
    let mut v: Vec<Target> = with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let arr = env.call_static_method(&class, "pickSources", "(Landroid/app/Activity;)[Ljava/lang/String;", &[JValue::Object(activity)])?.l()?;
        lines(env, arr)
    })
    .unwrap_or_default()
    .into_iter()
    .map(|(id, name)| Target { id, name })
    .collect();
    v.sort_by_key(|t| t.name.to_lowercase());
    v
}

/// Every app files can be sent to or opened with, for Settings: package
/// and name, by name.
pub fn share_apps() -> Vec<Target> {
    let mut v: Vec<Target> = with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let arr = env.call_static_method(&class, "shareApps", "(Landroid/app/Activity;)[Ljava/lang/String;", &[JValue::Object(activity)])?.l()?;
        lines(env, arr)
    })
    .unwrap_or_default()
    .into_iter()
    .map(|(id, name)| Target { id, name })
    .collect();
    v.sort_by_key(|t| t.name.to_lowercase());
    v
}

/// An app's icon ("package" or "package/activity"), `px` square, as RGBA.
pub fn app_icon(id: &str, px: i32) -> Option<Vec<u8>> {
    with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let t = env.new_string(id)?;
        let arr = env.call_static_method(&class, "appIcon", "(Landroid/app/Activity;Ljava/lang/String;I)[I", &[JValue::Object(activity), JValue::Object(&t), JValue::Int(px)])?.l()?;
        if arr.is_null() {
            return Ok(None);
        }
        let arr = jni::objects::JIntArray::from(arr);
        let mut px_argb = vec![0i32; (px * px) as usize];
        env.get_int_array_region(&arr, 0, &mut px_argb)?;
        Ok(Some(px_argb.into_iter().flat_map(|p| {
            let p = p as u32;
            [(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]
        }).collect()))
    })
    .flatten()
}

/// Hands a link from [`hand_out`] to one app (a [`Target`]'s id): to open
/// it (`view`), or as a share.
/// Hands several links (from [`hand_out`]) to the app `id` at once, as a share.
pub fn send_many_to(id: &str, uris: &[String], mime: &str) -> bool {
    with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let (t, m) = (env.new_string(id)?, env.new_string(mime)?);
        let list = env.new_object_array(uris.len() as i32, "java/lang/String", JObject::null())?;
        for (i, u) in uris.iter().enumerate() {
            let u = env.new_string(u)?;
            env.set_object_array_element(&list, i as i32, u)?;
        }
        env.call_static_method(
            &class,
            "sendManyTo",
            "(Landroid/app/Activity;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Z",
            &[JValue::Object(activity), JValue::Object(&t), JValue::Object(&list), JValue::Object(&m)],
        )?
        .z()
    })
    .unwrap_or(false)
}

pub fn send_to(id: &str, view: bool, uri: &str, mime: &str, name: &str) -> bool {
    with_env(|env, activity| {
        let class = helper(env, activity, "SlintAndroidJavaHelper")?;
        let (t, u, m, n) = (env.new_string(id)?, env.new_string(uri)?, env.new_string(mime)?, env.new_string(name)?);
        env.call_static_method(
            &class,
            "sendTo",
            "(Landroid/app/Activity;Ljava/lang/String;ZLjava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z",
            &[JValue::Object(activity), JValue::Object(&t), JValue::Bool(view.into()), JValue::Object(&u), JValue::Object(&m), JValue::Object(&n)],
        )?
        .z()
    })
    .unwrap_or(false)
}
