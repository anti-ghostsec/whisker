# Secure rooms (experimental)

Two options when creating a private, encrypted room. Both are fixed when the
room is made and can't be turned off later, so nobody can quietly downgrade a
room. Each device remembers what a room was made with: a server that later
shows the room as made without them isn't believed, not even after saying
you left it. A server that lies the first time a device sees the room can
still pass it off as an ordinary one, which shows no lock.

- **Hide the room's name, topic and picture** from servers (MSC4362,
  "encrypted state events"). Element can read these rooms with its labs
  option turned on; other apps show a room with no name.
- **Post-quantum lock** (Whisker only). Every message gets a second lock,
  ML-KEM-1024 (FIPS 203), under the usual Megolm encryption. Apps other than
  Whisker can't read these rooms at all. When they join, they're shown a
  notice that says so.

## What each protects against

Megolm room keys reach each device inside Olm envelopes made with
Curve25519. Someone who records those envelopes now could open them once a
large quantum computer exists ("harvest now, decrypt later"). That would give
them the room keys and every message. The messages themselves are AES-256,
which quantum computers don't break.

The post-quantum lock stops that recorded traffic from being read later. To
read a message, an attacker has to break Megolm/Olm *and* ML-KEM. If either
one holds, the message stays locked, so a room with the lock is never weaker
than one without.

What it doesn't protect against:

- **An active quantum attacker** who forges signatures while the room is in
  use (Ed25519 signs device keys and Megolm sessions). That needs a quantum
  computer during the conversation, not later. Signal's PQXDH has the same
  limit.
- **Membership and power levels.** Servers have to read these to decide who
  may join, post or kick, so they stay readable. The same goes for when
  messages are sent, their sizes, and who sends them.
- **A member's own device.** Anyone who can read the room can copy what they
  read.

## Post-quantum lock

### Keys

Each Whisker device, for each account, has its own ML-KEM-1024 key pair
(FIPS 203's strongest level, NIST category 5, the one CNSA 2.0 asks for).
Before 0.41.68 it was ML-KEM-768: the same 64-byte seed gives the new key,
which is published again after updating. Copies made for an
old key still open; none are made for one any more, so a device still on an
older Whisker gets no new secrets until it updates
(RustCrypto `ml-kem`; Whisker doesn't implement the primitive itself).

- **Where the private half lives.** Only its 64-byte seed is kept, inside
  the vault, never on a server and never in key backup.
- **How the public half is shared.** Each device publishes it in its
  account's profile (`org.whisker.pq.devices`), signed with the device's own
  Matrix key, so others find it without anything being posted in rooms.
  Receivers accept a key only if that signature checks out and the device
  is cross-signed by its owner. The owner's cross-signing identity must
  also be one you verified, or the first one Whisker saw for them: an
  identity that changed without being verified gets no secrets. This ties
  the key to the device the same way the device's own Matrix keys are tied
  to it, so a server can't swap in its own key.
- **Only if the server can't keep it** (no custom profile fields), the key
  is said once in the room instead, as a Megolm-encrypted
  `org.whisker.pq.device` event, under the same checks.
- The exact formats, for other apps that want to read the lock, are in
  [PQ_PROTOCOL.md](PQ_PROTOCOL.md).

### Room secrets (epochs)

A secure room's messages are locked with a room secret: 32 random bytes,
with a random id. Each secret is called an epoch.

**Handing a secret out.** The sender sends each reader's devices an
Olm-encrypted to-device message, `org.whisker.pq.keys`. That's the same way
Matrix hands out its own message keys. Nothing is posted in the room, so
other members' apps never see it and unread counts don't move. It's taken
only when Olm shows it came from the sender's cross-signed device, and the
sender is in the room. For each recipient device it holds:

- `kem`: an ML-KEM encapsulation to that device's key;
- `wrapped`: the secret under XChaCha20-Poly1305. The key is
  HKDF-SHA256 of the shared secret, with info
  `"whisker pq v1 wrap-1024" | room | epoch | sender | recipient`
  (`wrap` for copies made for ML-KEM-768 keys before 0.41.68).

Older Whisker versions posted these as room events, and those are still
read.

**When a new epoch starts.** Before sending, Whisker compares the devices
that should be able to read with those the current epoch went to.

- **A new epoch** when anyone left or was removed, a device's key changed,
  the epoch is a week old, or it has sealed 100 messages. People who leave
  can't read what comes after.
- **New devices of people already in the room** are handed the current
  epoch.
- **Someone new joins:** they're handed the current epoch only where the
  room's history setting already lets new members read back ("shared" or
  "world readable"). Elsewhere a new epoch starts, so they can't read what
  came before they joined.
- At most 1,000 devices can read a room under the lock.
- **Keys that turn up late.** Each epoch remembers who was in the room
  (joined or invited) when it was made. When a device of one of them
  publishes its key later (someone invited who hadn't joined when the
  first messages went out, an account that wasn't open, a new device of a
  member), the epoch's maker hands that device the epochs it should have,
  under the same checks as any reader. It looks for such devices when
  someone joins, in the minutes after each message it sends, and every
  half hour. Before, those messages stayed "waiting for their post-quantum
  key" for good. Only the maker of an epoch can hand it out, so it has to
  be online once after the key turns up.
- Two people may start an epoch at the same moment. Both stay valid,
  because every epoch has its own id.

**Where secrets are kept.** Every epoch's secret stays in the vault, so
older messages can still be read. None go to the server-side key backup,
which is protected only by Curve25519 math. Someone who breaks the backup
therefore still meets the post-quantum lock.

### Messages

Every event Whisker sends in a secure room is wrapped: messages, files,
replies, edits, reactions, polls, stickers, voice, hidden messages and call
signalling. A wrapped event looks like this:

```
type: org.whisker.pq.message
content: { v: 1, epoch, nonce, ct, m.relates_to? }
```

`ct` is XChaCha20-Poly1305 over `{type, content}` (the real event). The key
is HKDF-SHA256 of the epoch's secret, with info `"whisker pq v1 msg" | room`.
The AAD is `room | sender | epoch`. When unwrapping, Whisker checks that the
event's actual sender matches the AAD.

`m.relates_to` (threads, replies, edits, reactions) is copied outside the
lock so servers can group them. It was already readable under plain Megolm,
so this reveals nothing new.

A file's own key is inside `ct`, so the file is covered by the lock too.

**When something can't be read.** A message whose epoch hasn't reached this
device shows as "waiting for its post-quantum key", and it's read again
when the key arrives. Nothing is ever sent unwrapped in a secure room. If
there's no epoch to use, the send fails.

**When something arrives unwrapped.** A message, sticker or poll that comes
without the lock (sent from another app, or put in by a server) shows only
a warning in its place. Unwrapped reactions, votes and call signalling are
dropped. A wrapped message is opened only when Megolm says it really came
from the sender it names, so nobody can replay someone else's.

**A small lock on sealed messages.** Every message that came sealed (and
was opened) has a small 🔒 by its time, or in the margin for a message
under another from the same person, so it can be told apart from one with
only the usual encryption.

**Sending without the lock, by choice.** The padlock by the message box
turns the lock off for the open room's messages (until it's tapped again,
or Whisker restarts). They go with Megolm only, so other apps can read
them, and their content carries `"org.whisker.pq.off": true`. Whisker shows
such a message, with a note, only when Megolm says it really came from its
sender; anything else unwrapped still shows only the warning. Reactions,
votes and call signalling stay wrapped.

### The room itself

- The `m.room.create` content says `"org.whisker.secure": {"v": 1, "pq": true}`.
  This content can't be changed after the room is made.
- At creation, Whisker sends one ordinary encrypted notice saying the room
  needs Whisker. Other apps can read that notice, so someone opening the
  room in another app learns why it looks empty.
- Room info shows how many devices in the room can't read it.

## Hidden name, topic and picture

- The `m.room.encryption` content has
  `"io.element.msc4362.encrypt_state_events": true`, and the create content
  has `"org.whisker.secure": {..., "state": true}`.
- matrix-sdk (`experimental-encrypted-state-events`) encrypts state as it's
  sent and decrypts it as it syncs.
- The name and topic are left out of the createRoom request. If they were
  in it, the server would make them in plaintext. They're sent as encrypted
  state once the room exists.
- The picture is an encrypted file, and its key is in the encrypted state.
- Create, member, join-rule and power-level events stay readable, because
  servers need them.

## Not done yet

- Room pictures: in a room with a hidden name, setting a picture is refused
  for now. The picture file itself would be stored in plaintext on the
  server; only its address would be hidden.
- Devices must be cross-signed by their owner to receive a room's secrets.
  A device its owner hasn't verified can't read the room.

- Epochs made before version 0.41.68 don't say who was in the room, so
  they aren't handed to devices whose keys turn up late.
- A hidden name or topic sent before someone joined can't be read by them
  (they only get keys from when they joined, as in any Matrix room). The
  room's creator says them again when someone joins, and a name whose key
  arrives late is read again from the server (the SDK gives up on
  encrypted state it can't open when it syncs).
- The post-quantum lock covers events only, not the room's state.
- No outside review yet. Get the design and code checked by someone who
  knows cryptography before relying on it.

## Leaving and rotating

- **Leaving a room** (or being removed) forgets everything kept for it:
  its secrets, its members' keys, and that it was a secure room, so an
  unlocked vault doesn't list every secure room ever joined. Its messages
  can't be read here again.
- **Room secrets last a week** at most: then a new one starts, so a secret
  that leaks opens only that week's messages.
- **Who sent it.** Keys, secrets and sealed messages are taken only from a
  sender whose identity is the one first seen, or one verified since: a
  reset nobody verified (which a server can make, with a device of its own)
  is shown as a warning, never as that person.

## Elliptic curves

Matrix's own encryption (Olm and Megolm, key backup, cross-signing) rests on
elliptic curves alone: X25519 for agreeing keys (256-bit ECDH) and Ed25519 for
signatures. Whisker can't change that protocol, so in an encrypted room
without the post-quantum lock a thin line at the top of the room says so.
Its ✕ puts it away for that room until Whisker restarts, and Settings →
Privacy → **Security notes** turns such lines off altogether. Moving is a
switch in room info (**Post-quantum lock**): it makes a new room with the
same name and topic (hidden again if they were) and the lock, invites
everyone, and posts a notice with its link in the old one. A chat with one
person becomes a new direct chat. Nothing moves on its own.

**The padlock in other encrypted rooms.** Rooms made without the lock
have the same padlock by the message box, off unless turned on (it's kept
in the vault, per room). When it's on, this device's messages, stickers
and polls go sealed as in a room with the lock; reactions, votes and calls
don't, so other apps can still follow them. Other apps show nothing for a
sealed message. Whisker users in the room read it once your device has found their
published key and handed them the room secret (it has to be online once
after that). Sealed messages from others
are read there whether your padlock is on or not, and the room stays an
ordinary one: unsealed messages are shown as usual, and only a room made
with the lock refuses them.

The same room info has an **Encryption** switch for rooms that aren't
encrypted yet (once on, Matrix can't turn it off again).

## Your own devices

A device's key often syncs before the room key that opens it, and then
it used to be passed over until the sender next sent there (your other
sessions said "waiting for this message's post-quantum key" for good).
Now secrets come to each device directly, a device that can't be vouched
for yet is tried again over the next few minutes, and each device's key is
in its account's profile, where your other devices find it.

A device that was offline catches up by itself. Once it's back it asks for
every secret it finds missing, and keeps asking until each one comes, and it
hands out what it owes. A secret can only come from the device that made it,
so while that one is switched off, its message goes on waiting.

Messages are sent to the devices their owner has signed (the default key
sharing), and that includes your own: a device you signed in on but haven't
verified (with the recovery key or another device) gets no keys for what
your other devices send. A thin line at the top of the room says so while
it isn't verified; once it is, new messages are read, and earlier ones come
from key backup when it's on.

Connections to servers offer the post-quantum hybrid key exchange
(X25519MLKEM768) first, so recorded traffic can't be read later by breaking
the elliptic-curve part alone; servers without it still get X25519. Their
certificates are still checked the usual way (RSA or ECDSA).

Still resting on elliptic curves alone: who a post-quantum key belongs to
(vouched for by Ed25519 cross-signing), calls (DTLS-SRTP), update and
address-list signatures (Ed25519), and Tor's onion addresses.
