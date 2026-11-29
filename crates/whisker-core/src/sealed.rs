//! A file on disk that only this run of Whisker can read: what's written
//! is encrypted (AES-256-CTR) with a random key that's only ever in memory,
//! so if Whisker is stopped before it's removed, or the disk is read later
//! (an SSD keeps what was overwritten), it's noise. Used for a cleaned copy
//! of a big video being sent, which is too big for memory.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

/// The key of a sealed file: only in memory, wiped when dropped.
pub struct Key {
    k: zeroize::Zeroizing<[u8; 32]>,
    iv: [u8; 16],
}

impl Key {
    fn new() -> Key {
        let mut k = zeroize::Zeroizing::new([0u8; 32]);
        let mut iv = [0u8; 16];
        getrandom::fill(k.as_mut()).expect("the system's random numbers");
        getrandom::fill(&mut iv).expect("the system's random numbers");
        Key { k, iv }
    }

    fn cipher(&self) -> Aes256Ctr {
        use aes::cipher::KeyIvInit;
        Aes256Ctr::new((&*self.k).into(), (&self.iv).into())
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

/// Writes a new sealed file at `path`; [`Writer::finish`] gives its key.
pub struct Writer {
    file: io::BufWriter<std::fs::File>,
    cipher: Aes256Ctr,
    key: Key,
    buf: Vec<u8>,
}

impl Writer {
    pub fn create(path: &Path) -> io::Result<Writer> {
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        crate::vault::owner_only(path, false);
        let key = Key::new();
        Ok(Writer { file: io::BufWriter::with_capacity(1 << 20, file), cipher: key.cipher(), key, buf: Vec::new() })
    }

    pub fn finish(mut self) -> io::Result<Key> {
        self.file.flush()?;
        Ok(self.key)
    }
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        use aes::cipher::StreamCipher;
        self.buf.clear();
        self.buf.extend_from_slice(data);
        self.cipher.apply_keystream(&mut self.buf);
        self.file.write_all(&self.buf)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Reads a sealed file front to back, decrypted.
pub struct Reader {
    file: std::fs::File,
    cipher: Aes256Ctr,
}

impl Reader {
    pub fn open(path: &Path, key: &Key) -> io::Result<Reader> {
        Ok(Reader { file: std::fs::File::open(path)?, cipher: key.cipher() })
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use aes::cipher::StreamCipher;
        let n = self.file.read(buf)?;
        self.cipher.apply_keystream(&mut buf[..n]);
        Ok(n)
    }
}

/// A sealed file and its key.
#[derive(Debug)]
pub struct Sealed {
    pub path: PathBuf,
    pub key: Key,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_key_reads_it() {
        let dir = std::env::temp_dir().join(format!("whisker-sealed-{}", crate::vault::random_secret()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f");
        let plain: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).chain(*b"SECRET-PLACE").collect();
        let mut w = Writer::create(&path).unwrap();
        for piece in plain.chunks(7777) {
            w.write_all(piece).unwrap();
        }
        let key = w.finish().unwrap();
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(on_disk.len(), plain.len());
        assert!(!on_disk.windows(12).any(|w| w == b"SECRET-PLACE"), "written encrypted");
        let mut back = Vec::new();
        Reader::open(&path, &key).unwrap().read_to_end(&mut back).unwrap();
        assert_eq!(back, plain);
        // Another key reads noise.
        let mut other = Vec::new();
        Reader::open(&path, &Key::new()).unwrap().read_to_end(&mut other).unwrap();
        assert_ne!(other, plain);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
