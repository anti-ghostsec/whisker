# Hidden vaults on disk


On disk, Whisker keeps nothing but `settings.json` (theme and lock timer) and the
`vaults` folder. Each vault file holds its accounts *and* their Matrix stores, so there
is no per-account file or folder to count.

The `vaults` folder always holds more files than you have vaults. Whisker adds *decoys*
on first run, whenever a vault is created, and now and then on unlock. A decoy has the
same header and key-derivation cost as a real vault and a size from the same steps
(powers of two from 64 KiB; decoys go up to 16 MiB); its contents are random, so
without a passphrase nobody can tell it from a vault, and "Whisker made those" is always
a true answer. A vault is rewritten in place, so it keeps its creation time, and after
every write all files get the same timestamps, so nothing shows which one is in use.
Unlocking tries every file, so the time it takes doesn't reveal anything either.
A new vault is written in the middle of a burst of new decoys, at a random place in it,
so creation times don't single it out. A save interrupted by a crash leaves a recovery
file with a random name whose contents (including which vault it belongs to) are
encrypted with that vault's key; only unlocking that vault finishes and removes it.

Deleting a hidden vault (Settings → General → Hidden vaults: its passphrase, then
Delete) signs its accounts out, here and on their servers, and overwrites its file with
random bytes before rewriting it as a decoy. The file stays, so the folder holds as many
files as before, and nothing opens it again. The main vault can't be deleted this way.
On flash storage old blocks may linger until the device reuses them.

A hidden vault whose passphrase is forgotten can't be told apart from the decoys, so it
can't be deleted on its own. "Forgot a passphrase?…" in the same card destroys every
vault that isn't open at that moment instead (decoys included, which are made again):
unlock the hidden vaults you want to keep first. Any crash-recovery files go with them.
The destroyed vaults' accounts can't be signed out, since their keys go too; their
sessions stay listed on their servers until removed from another session.

While a vault is unlocked, its stores run from a RAM-backed folder (`$XDG_RUNTIME_DIR`
or `/dev/shm` on Linux), which is wiped when you lock. If Whisker crashes, what it left there is wiped the next
time Whisker starts, before any passphrase is asked for: a folder per account would
otherwise count the accounts of every vault that was open. Each account's folder there
gets a random name for that run, and is zero-filled before it's deleted. What's lost is what changed
since the last save into the vault (a few minutes at most). On Android it is in the app's
private storage.

On Windows there's no RAM folder to use without an administrator, so the running copy is on
disk while unlocked (its databases encrypted with a key kept in the vault, and wiped on
lock). Whisker's folders there are locked to your user alone: their access list lets in no
one else, not administrators' accounts, SYSTEM, or Windows' search index (an administrator
can still take them over). Videos you open are played from memory, and one played while it
downloads is kept in a file encrypted with a key only in memory, which Windows deletes when
it's closed. What does reach the disk unencrypted while unlocked: videos you send while
they're being shrunk or cleaned of metadata, for a moment. Windows can also write memory to
its page file or hibernation file, as with any program.

What this doesn't hide:

- **Size.** A vault whose accounts are in many big rooms can grow past the largest decoy
  size (16 MiB), and an unusually large file is probably a real vault.
- **Two copies of the folder.** A decoy never changes once it's made; a vault changes
  whenever it's used. Someone who copied your disk twice sees which files changed in
  between, and a changed file that the passphrase you gave doesn't open is another vault.
  Whisker can't churn the decoys to cover this: it can't tell a decoy from a vault it
  hasn't the passphrase for.
- **Deep forensics.** Filesystem journals, SSD wear-levelling, backups and snapshots can
  keep older copies or timings that no app can control. Use full-disk encryption.
- **Your servers.** A homeserver knows which accounts log in from the same IP unless you
  give them separate proxies.

