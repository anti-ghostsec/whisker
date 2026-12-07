# Plan: rewriting messages with a local AI before they're sent

Not built yet. This is the plan for later.

## Why

Settings → Spelling and each account's writing style already even out the
habits that rules can reach: spellings, slang, laughter, emoticons, capitals,
punctuation, curly quotes, "do not" against "don't". A writing-style model
trained on enough messages also learns what rules can't change: word choice,
how sentences are built and how long they are, and which small words someone
leans on ("just", "actually", "like"). Rewriting the whole message in other
words hides those too. It's the strongest defence known against authorship
analysis.

## Rules it must keep

- **Only on this device.** The rewrite runs on a model on your own machine
  (Ollama, llama.cpp's server, LM Studio: an OpenAI-compatible endpoint on
  localhost or the local network). Whisker refuses any endpoint that isn't
  local. Sending messages to an AI service would hand all of them to a third
  party, which is worse than the scrapers it's meant to defeat.
- **Off unless turned on**, per account, as a fourth choice in its Writing
  style card: "Rewritten by a local AI".
- **You see what's sent.** Two ways, picked in Settings:
  - *Check first* (the default): Send shows the rewritten message in the
    message box, highlighted. Enter sends it, Esc goes back to yours.
  - *Quietly*: it's sent rewritten, and the message's menu has "Show what I
    wrote" (kept on this device only).
- **Meaning first.** The prompt asks to keep the meaning, names, numbers,
  links, code, mentions, emoji and language. It must not add or drop facts,
  or change the tone much. A rewrite that loses a link, a mention, a number
  or code (checked after, without the model) is thrown away, and the message
  is sent with only the rules applied.
- **Fallback.** If the model is slow (over about 8 s) or down, the message
  goes out with the rules applied, and a quiet line says so once.
- **Not for code or commands.** Messages that are mostly code, "/commands",
  and replies of a few words (where rewriting adds little) are left to the
  rules.

## How it fits

1. `writing.rs`: the rules run first (`tidy`), then the rewrite. The account's
   style still applies after it, so the same model doesn't give every account
   the same voice.
2. A per-account "voice" in the prompt (short and plain, chatty, terse), picked
   at random like the style, so accounts that share a model don't share one
   style.
3. `whisker-agent` already talks to OpenAI-compatible servers: reuse its
   client, with a local-only address check and a short timeout.
4. Settings: endpoint and model (with "Test"), "Check first" or "Quietly".
   Each account's card gets the new choice.
5. Phones: only through a model on the local network (a PC running Ollama).
   No model runs on the phone itself.

## Tests

- The address check refuses anything not local, including DNS names that
  point outside.
- Links, mentions, numbers and code survive, or the rewrite is thrown away.
- Timeout and a model that's down fall back to the rules.
- "Check first" never sends without Enter.

## Limits to say plainly in Settings

It can't hide what you talk about, when you post, or which rooms you're in.
Timing and topics link accounts as well. It changes your words, so read
what it wrote when it matters.
