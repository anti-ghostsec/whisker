# Whisker's post-quantum lock: the protocol

This page is for people writing another Matrix client that wants to read and
send messages under Whisker's post-quantum lock. What the lock protects
against, and how it looks in Whisker, is in [SECURE_ROOMS.md](SECURE_ROOMS.md).

Everything here sits **on top of** normal Matrix end-to-end encryption:
every event below is also Megolm-encrypted (room events) or Olm-encrypted
(to-device messages). A reader needs both broken to read a message.

Version: `v: 1` in every event and entry. Base64 is standard alphabet
**without padding** everywhere.

## Building blocks

| What | Choice |
|---|---|
| KEM | ML-KEM-1024 (FIPS 203). Public key 1568 bytes, ciphertext 1568 bytes |
| KDF | HKDF-SHA256, salt `"whisker pq v1"` (ASCII) |
| AEAD | XChaCha20-Poly1305, 24-byte random nonce |
| Room secret | 32 random bytes |

**HKDF info** is a list of byte strings joined with a single `0x1f` byte
between them (no trailing separator). Output is always 32 bytes.

A device is named `user|device`, for example `@alice:example.org|ABCDEFGH`.

## 1. Each device's key

Each device keeps one ML-KEM-1024 key pair per account. Whisker stores only
the 64-byte seed (`d‖z` from FIPS 203) and never uploads the private half
anywhere (not to the server, not to key backup).

### Publishing it (primary)

The public key goes in the account's profile, under the custom profile field
`org.whisker.pq.devices` (MSC4133 / extended profiles). The field is an object
keyed by device id:

```json
{
  "ABCDEFGH": {
    "v": 1,
    "algorithm": "ML-KEM-1024",
    "user_id": "@alice:example.org",
    "device_id": "ABCDEFGH",
    "key": "<base64 of the 1568-byte public key>",
    "ts": 1765000000000,
    "signatures": { "@alice:example.org": { "ed25519:ABCDEFGH": "<base64>" } }
  }
}
```

- `signatures` is the device's own Ed25519 signature (its Matrix device
  key) over the entry's canonical JSON, with `signatures` and `unsigned`
  removed. This is the same signing method Matrix uses for device keys.
- When publishing, read the field first and change only your own entry.
  **Write the field only after reading it.** If reading fails with anything
  but "not found", don't write: you would wipe the other devices' keys.
- **Don't remove other devices' entries just because you don't know those
  devices yet.** A brand-new sibling device may not have reached you, and
  removing its entry hides it from everyone. Whisker prunes entries of
  removed devices only once the object reaches 8 entries (entries are
  about 7 kB with an identity signature, and a profile holds 64 kB).
- Publish when the device starts, and again now and then (Whisker: every
  3 hours) in case something overwrote it.

**Accept a published entry only if all of these hold:**

1. `user_id` is the profile's owner and `device_id` is the key it sits
   under.
2. `algorithm` is `ML-KEM-1024`.
3. The device exists in the owner's device list (`/keys/query`).
4. The signature verifies with that device's Ed25519 key.
5. The device is cross-signed by its owner's self-signing key, and not
   blacklisted.
6. The owner's master key is the one you first saw for them, or one you
   verified since. An unverified identity change gets nothing, because a
   server can create such a reset itself.
7. The key is the first one you saw for that device, in any room. **Pin
   the first key per device and never replace it.** A different key later
   is refused, whatever its `ts` says. Checks 1 to 6 all rest on elliptic
   curves (Ed25519, and Curve25519 for Olm). Someone who can break them for
   one device could otherwise swap its key and be handed every earlier
   secret owed to it. A device whose key really changed needs a new
   session (a new device id).

### Saying it in a room (fallback only)

Whisker posts its key in a room only when its server refuses custom profile
fields. It sends at most one event per room, and rarely more than three per
10 minutes:

```
type: org.whisker.pq.device    (Megolm-encrypted room event)
content: { "v": 1, "device_id": "ABCDEFGH", "key": "<base64 public key>",
           "ts": <ms>, "pq_signature": "<base64>" }   (last two: when the device has the identity)
```

Accept it only when Megolm's encryption info names that sender and device,
with checks 3 to 7 above. Timestamps never decide between two keys. Once
the sender's post-quantum identity is pinned (below), also require
`pq_signature` to be that identity's signature over the device's entry
(same message as for a published one, with this `ts`), unless the key is
one you already knew for that device.

### Asking a device for its key directly

Some servers refuse other servers' profile lookups (for privacy), so a
member's published key can't be read from yours, and since publishing
worked, their device never says it in a room either. When a member's
profile gives nothing and you know no key of theirs in a room, send their
cross-signed devices (at most once every 6 hours per member and room):

```
type: org.whisker.pq.key_request   (Olm-encrypted, via /sendToDevice)
content: { "v": 1, "room_id": "!room:server", "device_id": "<your device>",
           "published": <your published entry, as in the profile>,
           "identity": "<base64 identity key>" }   (identity: when you have one)
```

The device answers with the same content (its own `device_id`,
`published`, `identity`) as `org.whisker.pq.key_offer`, to the asking
device only. Either message is used only if Olm says `device_id` sent it,
that device is cross-signed by its owner (check 4), its owner is trusted
(check 6) and joined or invited to the room, and `published` passes checks
1 to 3 and 7 and the identity rules below. Then learn the key for that
room and hand the device the secrets it's owed.

### The account's post-quantum identity

Checks 1 to 6 rest on Ed25519. To make a **forged new device** fail even if
Ed25519 is broken, an account has a post-quantum identity: an ML-DSA-65 key
pair (FIPS 204), shared by the account's devices.

- **Where it lives:** its 32-byte seed (base64) is kept in the account's
  **secret storage** (SSSS) as the secret `org.whisker.pq.identity`.
  Secret storage is encrypted with AES-256 under the recovery key, which a
  quantum computer doesn't break. A device takes the seed when the
  recovery key is entered there, or makes it (and stores it) when the
  account has none. Making a new recovery key stores the device's seed
  again under the new key, so the identity stays the same.
- **A device verified with emoji** instead of the recovery key gets the
  seed from the device that verified it, once the emoji matched: wrapped
  like a room secret (section 2) to the new device's published ML-KEM key,
  with `room = ""`, `E = "org.whisker.pq.identity"` and `snd` the user,
  sent as an Olm-encrypted to-device message of type
  `org.whisker.pq.identity` with content `{ "v": 1, "sender_device": …,
  "copy": <copy> }`. Take it only from your own cross-signed device, and
  only if you have no identity yet.
- **Publishing:** the public key goes in the same profile field under the
  key `org.whisker.pq.identity`, as `{ "key": "<base64 1952-byte key>" }`.
  That isn't a device id, so older clients pass over it. Each device that
  has the seed signs its own entry and puts the signature in
  `unsigned.pq_signature` (base64), where older clients' Ed25519 check
  ignores it. The ML-DSA signature (context `whisker pq identity v1`,
  deterministic) covers the UTF-8 of `user_id`, `device_id`, `key` and
  `ts` (as a decimal), joined with the byte 0x1f.
- **Checking:** pin each user's identity key the first time you see it,
  like their master key (check 6). A different one later **never
  replaces it by itself**, however it arrives and even if you've verified
  the user in Matrix: that verification is Ed25519, the thing this identity
  guards against, so with Ed25519 broken a forged device of a verified
  person would bring the forger's identity. The new one is kept and shown
  to the person (its fingerprint, the first 12 bytes of SHA-256 of the
  key, beside the pinned one's) and is pinned only when they accept it,
  ideally after comparing it with the other person some other way.
  **Once a user's identity is pinned,
  accept a published entry only if it's signed by that identity, or its
  key is one you already knew for that device** (devices from before the
  identity keep working). An entry that fails this gets nothing until that
  device has the recovery key entered.

Someone whose identity you never saw is checked as before (checks 1 to 7).

## 2. Room secrets ("epochs")

A sender seals its messages with a room secret: 32 random bytes with a
random id (Whisker uses 16 random bytes, base64, so 22 characters; accept
ids up to 64 characters). Each sender makes its own secrets. A secret is
identified by `(room, sender user, epoch id)`.

### Wrapping a copy for one device

For recipient device `R = user|device`, with public key `pk`, a secret `S`
of epoch `E` in room `room`, made by sender user `snd`:

```
(kem_ct, shared) = ML-KEM-1024.Encaps(pk)
k     = HKDF(ikm = shared, info = ["wrap-1024", room, E, snd, R])
nonce = 24 random bytes
ct    = XChaCha20-Poly1305(k, nonce, plaintext = S, aad = R)
copy  = { "user": <R user>, "device": <R device>,
          "kem": base64(kem_ct), "wrapped": base64(nonce ‖ ct) }
```

To unwrap: decapsulate `kem` with your key, derive `k` the same way (with
your own `R`), and decrypt `wrapped[24..]` with nonce `wrapped[..24]`. Then
keep `S` under `(room, snd, E)`. Never replace a secret you already hold
for that triple.

### Handing it out: to-device (current)

Secrets go to devices as **Olm-encrypted to-device messages**. Nothing is
posted in the room, so other members' apps never see them and unread
counts don't move. One message goes per recipient user, holding the copies
for that user's devices:

```
type: org.whisker.pq.keys      (Olm-encrypted, via /sendToDevice)
content: {
  "v": 1,
  "room_id": "!room:example.org",
  "epoch": "<epoch id>",
  "sender_device": "<sender's device id>",
  "to": [ <copy>, ... ]
}
```

**On receipt, use it only if all of these hold:**

1. It arrived Olm-encrypted.
2. The Olm sender is the event's `sender`, and the Olm sender device is
   `sender_device`. The Olm session's Curve25519 key must be that device's.
3. That device is cross-signed by its owner and not blacklisted. If it
   isn't known as signed yet, Whisker checks again over about 6 minutes,
   because a to-device message isn't delivered twice.
4. The sender's identity passes check 6 of section 1.
5. The sender is joined to or invited in `room_id`.
6. A copy in `to` names your own user and device.

Then unwrap it with `room = room_id` and `snd = sender`.

**On the sender's side,** a device counts as handed a secret only once
the to-device message was really sent to it. `/sendToDevice` can fail for
a device, for example one with no Olm session and no one-time keys left.
A device it failed for is still owed the secret, and gets it on the next
try.

### Asking for a lost copy

A copy can still go missing: a to-device message that was lost, or a
device whose keys weren't loaded when it arrived. When a sealed message's
secret is still missing about 15 seconds after the message came, ask the
device that sent the message (Megolm says which; all the sender's devices
when it can't):

```
type: org.whisker.pq.request   (Olm-encrypted, via /sendToDevice)
content: {
  "v": 1,
  "room_id": "!room:example.org",
  "epoch": "<epoch id>",
  "requesting_device": "<your device id>",
  "published": { <this device's published entry, as in section 1> },
  "identity": "<the account's identity public key, if this device has it>"
}
```

`published` and `identity` are optional, but send them: the sender may
never have seen this device's key (their server couldn't fetch your
profile field, and a device whose key is published doesn't say it in
rooms), and then left this device out of every secret.

Ask again until the copy comes: at most once every 10 minutes for the same
secret, and less and less often (Whisker doubles the wait each time, up to
6 hours). An ask that couldn't be sent, because this device was offline,
doesn't count: send it as soon as the connection is back.

**On receipt, answer only if all of these hold.** Then send the copy as an
ordinary `org.whisker.pq.keys` to-device message:

1. The epoch is one this device made in that room. Otherwise, ignore it
   without answering.
2. It arrived Olm-encrypted from `requesting_device`, under checks 2 and 3
   of the hand-out above.
3. The asker is joined to or invited in the room, and their identity
   passes check 6 of section 1.
4. The device's key passes section 1 (including the pin), and the secret
   was made for that exact key, or while its owner was in the room and the
   device existed (see "Late keys" below). That is the same rule as for
   handing a late joiner their earlier secrets.

If the device's key isn't known, fetch its owner's published keys again;
if it's still not there, take the request's `published` entry, checked
exactly as a published one (it names this user and device, is for
ML-KEM-1024, is signed by the device's Matrix key, and is vouched for by
`identity` under the pin of section 1). A key learned this way counts as
said in the room, so later secrets include that device.

If the asking device or its owner can't be vouched for yet, look at the
request again over the next few minutes, since it comes only once. Answer
the same request at most once every 5 minutes. A request never
gets anyone a secret that a late hand-out wouldn't give them.

### Handing it out: in the room (old Whisker, still accepted)

Before this version, Whisker posted the same content as a Megolm-encrypted
**room** event of type `org.whisker.pq.keys`, without `room_id` (the room is
the one it's in). Accept those under the Megolm equivalents of the checks
above. Don't send them any more.

### When to make a new secret

Before each send, the sender works out the current **readers**:

- every device of every joined or invited member,
- whose key is known and accepted (section 1),
- that is cross-signed and not blacklisted,
- leaving out the sending device itself.

Keep using the current secret, handing it to any new readers first, unless
one of these is true:

- a device it went to is no longer a reader (someone left or was removed,
  a device was deleted, or a key changed);
- it's 7 days old, or it has sealed 100 messages;
- a reader belongs to a **user** who wasn't a member when it was made, and
  the room's `history_visibility` is not `shared` or `world_readable`.
  Such a room doesn't let newcomers read earlier messages, so the secret
  must not let them either.

When a new secret is needed, make one, hand copies to every reader, and
remember the user ids that were members at that moment, **and the device
ids those members had then** (from `/keys/query`, whether or not they have
a padlock key).

**Late keys.** A device whose key appears after a secret was made (a new
device, or someone invited who only just published) is owed every one of
your secrets made while its **user** was a member and not yet handed to
it, **if the device existed then**: it's among the devices remembered for
that secret, or nothing was known of its user's devices at the time (an
invitee whose devices hadn't been fetched). A device made later, forged or
not, never gets what was said before it existed. A new device of your own
reads earlier messages through key backup, not through these secrets. Send each one as a to-device message. Whisker looks for such devices:

- when a member joins;
- 3, 10, 30 and 90 seconds after each send;
- once a minute after starting, then every 30 minutes.

Only the maker of a secret can hand it out.

## 3. Sealed messages

Every event in a room under the lock is sent as:

```
type: org.whisker.pq.message   (then Megolm-encrypted as usual)
content: {
  "v": 1,
  "epoch": "<epoch id>",
  "nonce": "<base64, 24 bytes>",
  "ct": "<base64>",
  "m.relates_to": { ... }      // copied outside when present
}
```

```
k   = HKDF(ikm = S, info = ["msg", room])
aad = room ‖ 0x1f ‖ sender ‖ 0x1f ‖ epoch
ct  = XChaCha20-Poly1305(k, nonce, plaintext = JSON {"type": <real type>, "content": <real content>}, aad)
```

- **Opening:** find the secret by `(room, event sender, epoch)`. A message
  opens only with the sender the server names, so nobody can replay
  someone else's.
- **Check the sender with Megolm too:** Megolm's encryption info must name
  that same sender. Don't show a sealed message whose sender's identity
  fails check 6.
- **`m.relates_to`** (replies, threads, edits, reactions) stays outside so
  servers can group events. It was already visible under plain Megolm.
- **Never inside a sealed event:** state, or the three `org.whisker.pq.*`
  types. Ignore them if they appear there.
- **A redacted sealed event** has no `ct`. Treat it as the deletion it is.

## 4. Rooms

- **A room made with the lock** has, in its `m.room.create` content,
  `"org.whisker.secure": { "v": 1, "pq": true }` (and `"state": true` when
  its name is hidden too). Whisker refuses to show unsealed messages in
  such rooms, except its creator's one plain notice telling other apps that
  the room needs the lock.
- **Any other encrypted room** can carry sealed messages from a member who
  turned the padlock on. Unsealed messages there are shown as usual.
- **A message sent without the lock by choice** in a room with the lock has
  `"org.whisker.pq.off": true` in its content. Show it, with a note, only
  when Megolm confirms its sender.

## 5. Limits

- At most 1,000 reader devices per secret. Past that, Whisker refuses to
  seal in that room.
- At most 20,000 secrets kept per room (so a member can't grow your storage
  without limit), and 64 entries read per published profile field.

## What it doesn't cover

Who a key belongs to still rests on Ed25519 (device signatures and
cross-signing) for anyone whose post-quantum identity you haven't seen.
Pinning each device's first key (check 7) means breaking those later
can't swap a known device's key. Once you've seen someone's identity, a
forged new device of theirs fails its signature. And even before that, a
device that didn't exist when a secret was made is never handed it later.
What's left: the first identity you see for someone is trusted as it is,
as the first master key is. The lock protects recorded traffic from being opened later
by a quantum computer ("harvest now, decrypt later"). It doesn't protect
against an attacker who can forge signatures while you're talking. It
covers events, not room state, membership, timing or sizes. It hasn't had
an outside review yet.

## Keys made from the identity: bookmarks

The account's ML-DSA-65 identity seed (above) also yields symmetric keys for
the account's own data kept on the server: HKDF-SHA256 (salt "whisker pq
v1") over the seed, with info `account` 0x1f user id 0x1f purpose. Only
devices given the identity (through the recovery key or emoji
verification) can make them.

Bookmarks use purpose `bookmarks v1`. The list is JSON, deflated, prefixed
with its length (u32, little-endian) and padded with zeros to a power of two
(4 KiB at least), then sealed with XChaCha20-Poly1305 (random 24-byte nonce;
AAD `org.whisker.bookmarks` 0x1f user id 0x1f identity fingerprint). It's
kept in global account data `org.whisker.bookmarks`
(`{v, by, nonce, parts, ct}`, `by` the identity's fingerprint), with base64
ciphertext past 32 KiB in `org.whisker.bookmarks.1`, `.2`, … (written
before the first part). Devices merge lists per message, the later change
winning; a removal stays as a mark for 90 days. A copy sealed under another
identity is left alone.
