//! The second check on docs/SPEC.md: each test is written from a rule's
//! sentence there, not from the code. Where the inputs are few, every one is
//! tried; where they are sequences, the code is compared with a small model
//! built from the sentence. A rule's number (P1, V3, ...) names it in
//! SPEC.md.

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use whisker_core::pq::{self, DeviceKey, EPOCH_LIFETIME, EPOCH_MESSAGES, Keyring};
use whisker_core::vault::{self, Vault, VaultError};

/// Every sequence of `ops` up to `max` long (the empty one included).
fn sequences<T: Clone>(ops: &[T], max: usize) -> Vec<Vec<T>> {
    let mut all = vec![Vec::new()];
    let mut last = vec![Vec::new()];
    for _ in 0..max {
        let next: Vec<Vec<T>> = last.iter().flat_map(|s| ops.iter().map(move |o| [s.clone(), vec![o.clone()]].concat())).collect();
        all.extend(next.iter().cloned());
        last = next;
    }
    all
}

// P1-P4 ---------------------------------------------------------------------

#[derive(Clone, Debug)]
enum IdOp {
    See(&'static str),
    Accept(&'static str),
}

/// P1-P4 as sentences: the first identity seen is pinned; a different one
/// waits (the latest), never pinned by itself; only accepting the exact one
/// waiting pins it; seeing the pinned one again drops what waits.
#[derive(Default)]
struct IdModel {
    pin: Option<&'static str>,
    waiting: Option<&'static str>,
}

impl IdModel {
    /// Whether the identity is the pinned one (See), or was taken (Accept).
    fn apply(&mut self, op: &IdOp) -> bool {
        match *op {
            IdOp::See(x) => match self.pin {
                None => {
                    self.pin = Some(x);
                    true
                }
                Some(p) if p == x => {
                    self.waiting = None;
                    true
                }
                Some(_) => {
                    self.waiting = Some(x);
                    false
                }
            },
            IdOp::Accept(x) => {
                if self.waiting == Some(x) {
                    self.pin = Some(x);
                    self.waiting = None;
                    true
                } else {
                    false
                }
            }
        }
    }
}

#[test]
fn identity_pins_follow_the_rules() {
    const U: &str = "@a:x.org";
    let ops = ["A", "B", "C"].iter().flat_map(|&x| [IdOp::See(x), IdOp::Accept(x)]).collect::<Vec<_>>();
    let mut n = 0;
    for seq in sequences(&ops, 5) {
        let mut ring = Keyring::new();
        let mut model = IdModel::default();
        for (i, op) in seq.iter().enumerate() {
            let got = match op {
                IdOp::See(x) => ring.identity_pinned(U, x).0,
                IdOp::Accept(x) => ring.accept_identity(U, x),
            };
            let want = model.apply(op);
            let at = format!("{:?} at step {i}", &seq[..=i]);
            assert_eq!(got, want, "result: {at}");
            assert_eq!(ring.identity_pin(U).as_deref(), model.pin, "pin: {at}");
            let waiting = ring.identity_change(U).map(|(_, w)| w);
            assert_eq!(waiting.as_deref(), model.waiting, "waiting: {at}");
            // P1-P4 hold across a save too.
            let back = Keyring::from_json(&ring.to_json()).unwrap();
            assert_eq!(back.identity_pin(U).as_deref(), model.pin, "pin after a save: {at}");
            n += 1;
        }
    }
    assert!(n > 40_000);
}

// P5 ------------------------------------------------------------------------

#[test]
fn device_keys_are_kept_as_first_seen() {
    let keys = [B64.encode(DeviceKey::generate().public()), B64.encode(DeviceKey::generate().public())];
    // (room, device, key); device "" is leaving the room ("for good"
    // outlasts the rooms it was seen in).
    let mut ops = Vec::new();
    for room in ["!r1:x.org", "!r2:x.org"] {
        for device in ["A", "B"] {
            for k in 0..2 {
                ops.push((room, device, k));
            }
        }
        ops.push((room, "", 0));
    }
    for seq in sequences(&ops, 4) {
        let mut ring = Keyring::new();
        // P5 as a sentence: the first key seen for a device is the only one
        // ever taken for it.
        let mut first: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, &(room, device, k)) in seq.iter().enumerate() {
            if device.is_empty() {
                ring.forget_room(room);
                continue;
            }
            let want_ok = *first.entry(device).or_insert(k) == k;
            let got = ring.learn_key(room, "@a:x.org", device, &keys[k], i as u64).is_ok();
            assert_eq!(got, want_ok, "{:?}", &seq[..=i]);
            if i % 2 == 1 {
                ring = Keyring::from_json(&ring.to_json()).unwrap();
            }
        }
        // A refused key is never among the keys anything is handed to.
        for room in ["!r1:x.org", "!r2:x.org"] {
            for (name, key) in ring.keys(room) {
                let device = name.rsplit('|').next().unwrap();
                assert_eq!(B64.encode(key), keys[first[device]], "{seq:?}");
            }
        }
    }
}

// P6 ------------------------------------------------------------------------

#[test]
fn device_trust_table() {
    // (owner has an identity pinned, signed by it, this key already known) → used.
    // Written out row by row from P6's sentence.
    let table = [
        (false, false, false, true),  // no identity pinned
        (false, false, true, true),
        (false, true, false, true),
        (false, true, true, true),
        (true, false, false, false), // pinned, unsigned, new key: refused
        (true, false, true, true),   // pinned, unsigned, but known already
        (true, true, false, true),   // signed by the pinned identity
        (true, true, true, true),
    ];
    for (pinned, signed, known, want) in table {
        assert_eq!(pq::device_trusted(pinned, signed, known), want, "pinned {pinned}, signed {signed}, known {known}");
    }
}

// P7 ------------------------------------------------------------------------

#[test]
fn master_key_pins_follow_the_rules() {
    const U: &str = "@a:x.org";
    let ops = [("M1", false), ("M1", true), ("M2", false), ("M2", true)];
    for seq in sequences(&ops, 5) {
        let mut ring = Keyring::new();
        let mut pin: Option<&str> = None;
        for (i, &(key, verified)) in seq.iter().enumerate() {
            // P7: first seen is pinned; a different one only if verified.
            let want = match pin {
                None => {
                    pin = Some(key);
                    true
                }
                Some(p) if p == key => true,
                Some(_) if verified => {
                    pin = Some(key);
                    true
                }
                Some(_) => false,
            };
            assert_eq!(ring.pinned(U, key, verified), want, "{:?}", &seq[..=i]);
        }
    }
}

// E1 ------------------------------------------------------------------------

#[test]
fn secret_rotation_table() {
    const ROOM: &str = "!r:x.org";
    const ME: &str = "@a:x.org";
    let a = "@a:x.org|A#f".to_owned();
    let b = "@b:x.org|B#f".to_owned();
    let b_phone = "@b:x.org|B2#f".to_owned();
    let c = "@c:x.org|C#f".to_owned();
    let made = 1_000_000;
    // Every combination of E1's conditions, and its edges.
    for removed in [false, true] {
        for age in [0, EPOCH_LIFETIME, EPOCH_LIFETIME + 1] {
            for sealed in [0, EPOCH_MESSAGES - 1, EPOCH_MESSAGES] {
                for joined in ["nobody", "a member's new device", "a new person"] {
                    for read_back in [false, true] {
                        let mut ring = Keyring::new();
                        let to: BTreeSet<String> = [a.clone(), b.clone()].into();
                        let members: BTreeSet<String> = ["@a:x.org".to_owned(), "@b:x.org".to_owned()].into();
                        let (id, _) = ring.new_epoch(ROOM, ME, to, members, made);
                        ring.start_sending(ROOM, &id);
                        for _ in 0..sealed {
                            ring.count_sent(ROOM, ME, &id);
                        }
                        let mut now: BTreeSet<String> = [a.clone()].into();
                        if !removed {
                            now.insert(b.clone());
                        }
                        match joined {
                            "a member's new device" => {
                                now.insert(b_phone.clone());
                            }
                            "a new person" => {
                                now.insert(c.clone());
                            }
                            _ => {}
                        }
                        let keeps = !removed && age <= EPOCH_LIFETIME && sealed < EPOCH_MESSAGES && (joined != "a new person" || read_back);
                        let got = ring.sending(ROOM, ME, &now, made + age, read_back);
                        assert_eq!(got.is_some(), keeps, "removed {removed}, age {age}, sealed {sealed}, joined {joined}, read_back {read_back}");
                        if let Some((got_id, _, new)) = got {
                            assert_eq!(got_id, id);
                            // Whoever it hasn't reached yet is named, to be handed it.
                            let want_new: BTreeSet<String> = now.iter().filter(|d| **d != a && **d != b).cloned().collect();
                            assert_eq!(new, want_new);
                        }
                    }
                }
            }
        }
    }
}

// E2 ------------------------------------------------------------------------

#[test]
fn secrets_are_handed_again_only_to_who_had_them() {
    const ROOM: &str = "!r:x.org";
    const ME: &str = "@a:x.org";
    let mut ring = Keyring::new();
    // Made for one key of Bob's, while Bob (with devices B1, B2) and Carol
    // (devices unknown then) were members. Dave was not a member.
    let (id, secret) = ring.new_epoch(ROOM, ME, ["@b:x.org|B1#k1".to_owned()].into(), ["@b:x.org".to_owned(), "@c:x.org".to_owned()].into(), 1);
    ring.set_existing(ROOM, ME, &id, ["@b:x.org|B1".to_owned(), "@b:x.org|B2".to_owned()].into());
    let cases = [
        ("@b:x.org", "@b:x.org|B1#k1", true, "the exact key it was made for"),
        ("@b:x.org", "@b:x.org|B1#k2", true, "a member's device that existed then, with a new key"),
        ("@b:x.org", "@b:x.org|B2#k9", true, "a member's other device that existed then"),
        ("@b:x.org", "@b:x.org|B3#k3", false, "a member's device made since"),
        ("@c:x.org", "@c:x.org|C1#k4", true, "a member none of whose devices were known then"),
        ("@d:x.org", "@d:x.org|D1#k5", false, "not a member then"),
        ("@d:x.org", "@b:x.org|B1#k1", true, "asking as the exact key it was made for"),
    ];
    for (user, reader, want, why) in cases {
        let got = ring.again(ROOM, ME, user, reader, &id);
        assert_eq!(got.is_some(), want, "{why}");
        if let Some(s) = got {
            assert_eq!(s.bytes(), secret.bytes());
        }
    }
    assert!(ring.again(ROOM, ME, "@b:x.org", "@b:x.org|B1#k1", "no-such-epoch").is_none());
}

// E3 ------------------------------------------------------------------------

#[test]
fn leaving_forgets_the_room() {
    const ROOM: &str = "!r:x.org";
    let mut ring = Keyring::new();
    let (id, _) = ring.new_epoch(ROOM, "@a:x.org", BTreeSet::new(), BTreeSet::new(), 1);
    ring.mark_pq(ROOM);
    ring.learn_key(ROOM, "@b:x.org", "B", &B64.encode(DeviceKey::generate().public()), 1).unwrap();
    assert!(ring.knows(ROOM));
    assert!(ring.forget_room(ROOM));
    assert!(!ring.knows(ROOM));
    assert!(ring.epoch(ROOM, "@a:x.org", &id).is_none());
    assert!(ring.keys(ROOM).is_empty());
    assert!(!ring.is_pq(ROOM));
}

// E4 ------------------------------------------------------------------------

#[test]
fn a_room_made_with_the_lock_keeps_it() {
    const ROOM: &str = "!r:x.org";
    let mut ring = Keyring::new();
    // A mark no creation event stood behind can still be taken back.
    ring.mark_pq(ROOM);
    assert!(ring.unmark_pq(ROOM));
    assert!(ring.note_made(ROOM, true, true) && !ring.note_made(ROOM, true, true));
    ring.mark_pq(ROOM);
    assert!(!ring.unmark_pq(ROOM) && ring.is_pq(ROOM));
    assert!(!ring.note_made(ROOM, false, false));
    // Kept after leaving and across a restart, without naming the room.
    ring.forget_room(ROOM);
    let json = ring.to_json();
    assert!(!json.contains(ROOM));
    let kept = Keyring::from_json(&json).unwrap();
    assert_eq!(kept.made(ROOM), (true, true));
    assert_eq!(kept.made("!other:x.org"), (false, false));
}

// V1-V5 ---------------------------------------------------------------------

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("whisker-spec-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn saved_vault(dir: &Path, secret: &str) -> PathBuf {
    let path = dir.join("a.vault");
    Vault::create(&path, secret).unwrap().save(&serde_json::json!({"secret": "kept inside"})).unwrap();
    path
}

#[test]
fn vaults_open_only_with_their_secret() {
    let dir = temp_dir("v1");
    let path = saved_vault(&dir, "right passphrase");
    let (_, v) = Vault::open::<serde_json::Value>(&path, "right passphrase").unwrap();
    assert_eq!(v["secret"], "kept inside");
    for wrong in ["", "right passphras", "right passphrase ", "Right passphrase"] {
        assert!(matches!(Vault::open::<serde_json::Value>(&path, wrong), Err(VaultError::Decrypt)), "{wrong:?} opened it");
    }
    // Keyfiles change the secret: the passphrase alone, or with the wrong
    // keyfile, no longer opens a vault saved with one.
    let kf = dir.join("key");
    vault::make_keyfile(&kf).unwrap();
    let other = dir.join("other");
    vault::make_keyfile(&other).unwrap();
    let with = vault::with_keyfiles("pass", std::slice::from_ref(&kf)).unwrap();
    let p2 = dir.join("b.vault");
    Vault::create(&p2, &with).unwrap().save(&1).unwrap();
    assert!(Vault::open::<i32>(&p2, &with).is_ok());
    assert!(Vault::open::<i32>(&p2, "pass").is_err());
    assert!(Vault::open::<i32>(&p2, &vault::with_keyfiles("pass", &[other]).unwrap()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_changed_byte_is_refused() {
    let dir = temp_dir("v2");
    let path = saved_vault(&dir, "p");
    let good = std::fs::read(&path).unwrap();
    // A byte in each part: magic, salt, cost, nonce, sealed body, last byte.
    for at in [0, 10, 25, 29, 40, 60, good.len() / 2, good.len() - 1] {
        let mut bad = good.clone();
        bad[at] ^= 0x01;
        std::fs::write(&path, &bad).unwrap();
        assert!(Vault::open::<serde_json::Value>(&path, "p").is_err(), "byte {at} changed and it still opened");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn kdf_cost_outside_bounds_is_refused() {
    let dir = temp_dir("v3");
    let path = saved_vault(&dir, "p");
    let good = std::fs::read(&path).unwrap();
    // Memory cost in KiB at bytes 24..28, passes at 28..32.
    let mib = |m: u32| m * 1024;
    let cases: [(u32, u32, bool); 8] = [
        (mib(8) - 1, 3, false),
        (mib(8), 3, true),
        (mib(1024), 3, true),
        (mib(1024) + 1, 3, false),
        (u32::MAX, 3, false), // would be ~4 TiB if derived
        (mib(64), 0, false),
        (mib(64), 16, true),
        (mib(64), 17, false),
    ];
    for (m, t, in_bounds) in cases {
        let mut f = good.clone();
        f[24..28].copy_from_slice(&m.to_le_bytes());
        f[28..32].copy_from_slice(&t.to_le_bytes());
        std::fs::write(&path, &f).unwrap();
        if in_bounds {
            // Not refused as a format: it gets as far as deriving a key,
            // which then doesn't open it (the cost is part of what's sealed).
            // Deriving 1 GiB is skipped here, it's just slow.
            if m <= mib(64) {
                assert!(matches!(Vault::open::<serde_json::Value>(&path, "p"), Err(VaultError::Decrypt)), "m {m} t {t}");
            }
        } else {
            let start = std::time::Instant::now();
            assert!(matches!(Vault::open::<serde_json::Value>(&path, "p"), Err(VaultError::Format)), "m {m} t {t} wasn't refused");
            assert!(start.elapsed() < std::time::Duration::from_millis(500), "m {m} t {t}: a key was derived first");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vault_and_decoy_sizes_are_steps() {
    let dir = temp_dir("v4");
    let path = dir.join("a.vault");
    let v = Vault::create(&path, "p").unwrap();
    for len in [0usize, 10, 60_000, 70_000, 300_000, 1_100_000] {
        v.save(&"x".repeat(len)).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size.is_power_of_two() && size >= 64 * 1024, "{len} bytes saved as {size}");
        assert!(vault::is_stepped(size));
    }
    for i in 0..20 {
        let d = dir.join(format!("d{i}.vault"));
        vault::write_decoy(&d).unwrap();
        let size = std::fs::metadata(&d).unwrap().len();
        assert!(size.is_power_of_two() && (64 * 1024..=16 * 1024 * 1024).contains(&size), "decoy of {size}");
        assert!(Vault::open::<serde_json::Value>(&d, "p").is_err());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keyfile_rules() {
    let dir = temp_dir("v5");
    let write = |name: &str, bytes: &[u8]| {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    };
    let a = write("a", b"first keyfile");
    let b = write("b", b"second keyfile");
    let big = vec![7u8; 1024 * 1024];
    let mut bigger = big.clone();
    bigger.extend_from_slice(b"past the first MiB");
    let one_mib = write("mib", &big);
    let more = write("more", &bigger);
    let mut changed_early = big.clone();
    changed_early[100] = 8;
    let early = write("early", &changed_early);
    let empty = write("empty", b"");
    let k = |files: &[&PathBuf]| vault::with_keyfiles("pass", &files.iter().map(|p| (*p).clone()).collect::<Vec<_>>()).map(|s| s.to_string());

    // Order doesn't matter.
    assert_eq!(k(&[&a, &b]).unwrap(), k(&[&b, &a]).unwrap());
    // Every keyfile is needed.
    assert_ne!(k(&[&a, &b]).unwrap(), k(&[&a]).unwrap());
    assert_ne!(k(&[&a, &b]).unwrap(), k(&[&b]).unwrap());
    assert_ne!(k(&[&a]).unwrap(), k(&[]).unwrap());
    // Only the first MiB counts.
    assert_eq!(k(&[&one_mib]).unwrap(), k(&[&more]).unwrap());
    assert_ne!(k(&[&one_mib]).unwrap(), k(&[&early]).unwrap());
    // An empty file is refused, alone or with others.
    assert!(k(&[&empty]).is_err());
    assert!(k(&[&a, &empty]).is_err());
    // No keyfiles: the passphrase alone.
    assert_eq!(k(&[]).unwrap(), "pass");

    // M2: the same bytes kept in memory count the same.
    let in_memory = PathBuf::from("/nowhere/whisker-spec-memory/a");
    whisker_core::memfiles::insert(in_memory.clone(), b"first keyfile".to_vec());
    assert_eq!(k(&[&in_memory, &b]).unwrap(), k(&[&a, &b]).unwrap());
    whisker_core::memfiles::remove(&in_memory);
    let _ = std::fs::remove_dir_all(&dir);
}

// M1 ------------------------------------------------------------------------

#[tokio::test]
async fn memory_files_stay_in_memory() {
    let dir = temp_dir("m1");
    let path = dir.join("picked").join("photo.jpg");
    whisker_core::memfiles::insert(path.clone(), b"picture bytes".to_vec());
    assert_eq!(whisker_core::memfiles::read(&path).await.unwrap(), b"picture bytes");
    let _ = vault::with_keyfiles("p", std::slice::from_ref(&path)).unwrap();
    assert!(!path.exists() && !path.parent().unwrap().exists(), "a memory file was written to disk");
    whisker_core::memfiles::remove(&path);
    assert!(whisker_core::memfiles::read(&path).await.is_err(), "let go, it's gone");
    let _ = std::fs::remove_dir_all(&dir);
}
