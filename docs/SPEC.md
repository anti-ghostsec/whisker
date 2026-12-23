# Whisker's security rules

This page lists, as plain sentences, what Whisker's security-critical parts
must and must never do. It is the reference: when the code and this page
disagree, the code is wrong until this page is changed on purpose.

## How this page is used

- **The rule comes first.** A change to one of these behaviours changes the
  rule here first, in the same commit as the code, and says why.
- **Every rule is checked twice.** Once by the code's own unit tests, and
  once by a test in [`crates/whisker-core/tests/spec.rs`](../crates/whisker-core/tests/spec.rs)
  that is written from the sentence on this page, not from the code. Where
  the inputs are few, that test tries every one of them. Where they are
  sequences, it compares the code with a small model built from the
  sentence. A rule written down in only one place passes a consistent
  mistake. The second check is there to catch that.
- **"Checked by hand"** marks a rule that lives in the interface, where no
  automated test reaches yet. Those are checked on a device before release.
- **New rules** get the next number in their section. Numbers are never
  reused, so a commit or an issue can cite one.

This is not a proof of correctness, and Whisker makes no "verified" claim.
It is the list of things that must stay true, kept where it can be read
and argued with.

## P. Post-quantum identities and device keys

Background: [PQ_PROTOCOL.md](PQ_PROTOCOL.md). Each account has an ML-DSA-65
identity, and each device has an ML-KEM-1024 key signed by it. Matrix's
own trust (cross-signing, verification) is Ed25519, which a quantum
computer breaks, so nothing in this section may rest on it alone.

| # | Rule | Code | Checked by |
|---|---|---|---|
| P1 | The first post-quantum identity seen for a person is pinned. | `Keyring::identity_pinned` | spec.rs `identity_pins_follow_the_rules` |
| P2 | A different identity for that person is never pinned by itself: not when it is seen again, and not when the person is verified in Matrix. It is held as a change waiting for this account's person (the latest one seen, if several came). | `Keyring::identity_pinned`, `secure::with_identity` | spec.rs `identity_pins_follow_the_rules` |
| P3 | A waiting change is pinned only when this account's person accepts it, and only the exact identity they were shown. Accepting anything else changes nothing. | `Keyring::accept_identity` | spec.rs `identity_pins_follow_the_rules` |
| P4 | When the pinned identity is seen again, a waiting change is dropped. | `Keyring::identity_pinned` | spec.rs `identity_pins_follow_the_rules` |
| P5 | The first ML-KEM key seen for a device is kept for good. A different key for that device, in any room, at any time, is refused and is never handed anything. | `Keyring::learn_key` | spec.rs `device_keys_are_kept_as_first_seen` |
| P6 | A device's key is used only if it is signed by its owner's pinned identity, or its owner has no identity pinned, or that same key was already known for that device. | `pq::device_trusted`, used by `secure::with_identity` and room key handling | spec.rs `device_trust_table` |
| P7 | A person's Matrix master key is pinned when first seen. A different one is taken only if the person is verified in Matrix; otherwise their devices get no secure room's secrets. (This one does rest on Ed25519: it mirrors Matrix's own rule. P2 is what guards against a broken Ed25519.) | `Keyring::pinned`, `secure::trusted_owner` | spec.rs `master_key_pins_follow_the_rules` |

## E. Room secrets (epochs)

| # | Rule | Code | Checked by |
|---|---|---|---|
| E1 | A device keeps sending with its current room secret only while all of these hold: every device it was handed to is still in the room; it is at most a week old; it has sealed fewer than 100 messages; and either nobody new has joined, or the room lets new members read what came before they joined. Otherwise a new secret is made. | `Keyring::sending` | spec.rs `secret_rotation_table` |
| E2 | A secret is handed again to a device that asks only if it was made for that exact key, or the asking person was a member when it was made and that device existed then (or none of that person's devices were known then). Anyone else is refused. | `Keyring::again` | spec.rs `secrets_are_handed_again_only_to_who_had_them` |
| E3 | Leaving a room forgets everything kept for it, except that it was made with the lock or a hidden name (E4). That is kept as a keyed fingerprint, which doesn't say which room it is. | `Keyring::forget_room` | spec.rs `leaving_forgets_the_room` |
| E4 | Once a room's creation event has said it has the lock or a hidden name, the room has it for good on that device. A later creation event without it changes nothing, nor does being told the account left. | `secure::settle`, `Keyring::made` | spec.rs `a_room_made_with_the_lock_keeps_it`, secure.rs `a_server_cannot_take_the_lock_away` |
| E5 | Someone who left or was removed counts as gone from the next message on, as soon as this device or the server's own list says so. | `secure::member_ids` | secure.rs `removed_members_are_out_at_once` |
| E6 | Turning the padlock off counts for one account in one room, never for another account. | `secure::lock_off` | secure.rs `the_padlock_is_each_accounts_own` |

## V. Vaults

Background: [VAULTS.md](VAULTS.md).

| # | Rule | Code | Checked by |
|---|---|---|---|
| V1 | A vault opens only with the passphrase (and keyfiles) it was saved with. Anything else is refused and reveals nothing of the contents. | `Vault::open` | spec.rs `vaults_open_only_with_their_secret` |
| V2 | A vault file with any byte changed is refused. | `Vault::open` | spec.rs `a_changed_byte_is_refused` |
| V3 | A vault file asking for a key-derivation cost outside 8 MiB to 1 GiB and 1 to 16 passes is refused before any key is derived. | `Vault::open` | spec.rs `kdf_cost_outside_bounds_is_refused` |
| V4 | Every vault file and every decoy is a power of two in size, at least 64 KiB, so size says nothing about what is inside or whether it is real. | `vault::file_size`, `write_decoy` | spec.rs `vault_and_decoy_sizes_are_steps` |
| V5 | With keyfiles, every keyfile is needed and their order does not matter. Only a keyfile's first 1 MiB counts. An empty file is refused as a keyfile. | `vault::with_keyfiles` | spec.rs `keyfile_rules` |
| V6 | An unlocked vault holds the derived key, never the passphrase. | `Vault` (its fields) | Checked by hand (structural) |

## M. Files kept in memory

| # | Rule | Code | Checked by |
|---|---|---|---|
| M1 | A file kept in memory (picked from another app or pasted on Android) is read from memory and never written to the phone's storage under its path. | `memfiles` | spec.rs `memory_files_stay_in_memory` |
| M2 | A keyfile kept in memory counts the same as the same bytes on disk. | `vault::with_keyfiles` | spec.rs `keyfile_rules` |
| M3 | Locking lets go of every file kept in memory and shreds the media folder. | `Controller::lock` | Checked by hand |

## U. Confirmations in the interface

| # | Rule | Code | Checked by |
|---|---|---|---|
| U1 | With "Ask before forwarding" on (the default), forwarding a message or sharing into Whisker asks "Send here?" for the chosen room, and nothing is sent until "Send here" is pressed. | `app.slint` (`forward-asking`) | Checked by hand |
| U2 | A changed post-quantum identity is shown in Room info, with "Accept new identity". Nothing else accepts it. | `app.slint`, `accept_pq_identity` | Checked by hand |

## How well the second check works

Checked on 2026-12-10 the way Tod's Verus audit suggests: a plausible bug
was planted in the code for each numbered rule with an automated test, one
at a time, and `cargo test -p whisker-core --test spec` was run on it. All
13 were caught. The first run missed one (device keys remembered only per
room, which leaving and rejoining a room would undo), and the P5 test was
widened to leave rooms. Do this again when a rule is added or changed.
