# What leaves the device

Every way Whisker reaches another computer, which proxy and Tor circuit it
uses, and what the other side learns. A change that adds a new one adds a
row here and is reviewed for it; `crates/whisker-core/tests/leak.rs` checks
that nothing goes around an account's proxy.

All of Whisker's own HTTP clients start from `tls::http_builder`. It never
reads proxy settings from the environment, and it never follows a redirect
from https to plain http. Logging is off unless `RUST_LOG` is set, and even
then it only goes to the terminal.

## Circuits

An account with a proxy gets a made-up SOCKS login for it (`circuit.rs`).
Tor keeps different logins on different circuits, so two accounts on the
same Tor never share an exit. The circuits are:

- **Account** (`circuit::account`): everything for that account's own server.
- **Fetch** (`circuit::fetch`): one per account *and* site, for link
  previews and videos.
- **App** (`circuit::app`): one per purpose (updates, the address list),
  made afresh each run, using the first proxy any account has. It is kept
  after the vaults lock, so these fetches never fall back to going direct.

When a vault opens, its accounts connect one after another, after a random
wait of up to 3 s each (15 s behind a proxy). After a failure they come back
with a random delay too (2 s, or 10 s behind a proxy), so a network change
or a Tor restart doesn't bring every account back in the same second.

## Connections

| What | Goes to | Through | Who learns what |
|---|---|---|---|
| Messages, sync, keys, uploads, the account's own media | the account's homeserver | account circuit | the server: everything a Matrix server sees. Presence is always "offline". |
| Server discovery (`.well-known`), checking a move | the server's domain, and addresses from anoncat's signed list | account circuit | that domain: that the account is looking it up |
| Media from other servers (`media_fetch`) | through the own server, or the file's own server when Settings allows | account circuit | the file's server (only when allowed): the IP or exit, and which file |
| Link previews | the linked site (or the Invidious server chosen in Settings, for YouTube) | fetch circuit (per site) | the site: one fetch of that page. Without a proxy it gets this device's IP. Previews can be turned off. |
| Playing a YouTube video in the message | the chosen Invidious server | fetch circuit | that server: which video |
| Looking for updates, downloading one | api.github.com and GitHub's release files | app circuit ("updates") | GitHub: that a Whisker is asking, and which version |
| anoncat's address list | anoncat.cc, anoncat.gleeze.com, raw.githubusercontent.com, and onions (only through a proxy) | app circuit ("addresses") | those hosts: that a Whisker with an anoncat account is asking |
| Calls | the TURN relay that the account's own server names | relay only, never peer to peer | the relay: the call's (encrypted) sound. Accounts with a proxy don't call. |
| Sign-up steps (captcha, the server's own page) | the homeserver, and the captcha provider it names | account circuit (the captcha page opens in the app) | the provider: whatever its captcha does |
| The AI agent (`whisker-agent`) | the AI service set up for it | the agent's own proxy setting | the service: what the agent is asked to do |
| The agent's web fetches | sites the agent opens | the agent's proxy, `safe_web` checks | each site: one fetch |

Anything not in this table must not connect anywhere.
