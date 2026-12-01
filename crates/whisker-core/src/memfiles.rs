//! Files kept only in memory, under a path of their own name.
//!
//! On Android, a file picked from another app (Files, a gallery, Enclave)
//! is read into memory rather than copied to the phone's storage. It gets a
//! path that doesn't exist on disk, so the code that handles picked files
//! by path (sending, keyfiles, pictures) works the same; those places look
//! here first with [`read`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

static FILES: Mutex<Option<HashMap<PathBuf, Arc<Vec<u8>>>>> = Mutex::new(None);

/// Keeps `data` in memory under `path`.
pub fn insert(path: PathBuf, data: Vec<u8>) {
    FILES.lock().unwrap().get_or_insert_with(HashMap::new).insert(path, Arc::new(data));
}

/// The bytes kept under `path`, if any.
pub fn get(path: &Path) -> Option<Arc<Vec<u8>>> {
    FILES.lock().unwrap().as_ref()?.get(path).cloned()
}

/// Lets go of what's kept under `path`.
pub fn remove(path: &Path) {
    if let Some(m) = FILES.lock().unwrap().as_mut() {
        m.remove(path);
    }
}

/// Lets go of everything.
pub fn clear() {
    FILES.lock().unwrap().take();
}

/// A file's bytes: from memory if kept here, else from disk.
pub async fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    match get(path) {
        Some(d) => Ok(d.to_vec()),
        None => tokio::fs::read(path).await,
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn memory_first() {
        let p = std::path::PathBuf::from("/nowhere/whisker-memfile-test/a.txt");
        assert!(super::read(&p).await.is_err());
        super::insert(p.clone(), b"hi".to_vec());
        assert_eq!(super::read(&p).await.unwrap(), b"hi");
        super::remove(&p);
        assert!(super::get(&p).is_none());
    }
}
