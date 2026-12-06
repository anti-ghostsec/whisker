# How other apps show Whisker's messages

Other Matrix apps decide for themselves how a message looks. A picture
that passes their checks shows as a picture. One that fails shows as a
generic **file tile**: a name, a size and a download button. Whisker's own
messages are tested against these rules in
`crates/whisker-core/src/compliance.rs`.

## Element Web

Taken from `apps/web/src/components/views/messages/MessageEvent.tsx`
(`validateImageOrVideoMimetype`, `validateStickerMimetype`) in
[element-hq/element-web](https://github.com/element-hq/element-web) at
commit `836cddcbf3db11026a1e1f05fc896e7061c2fd24` (December 2026).

An `m.image` or `m.video` message is shown as a picture or video only if
all of these hold. If any fails, it falls back to the file tile:

1. **The file name has an image or video extension.** The name is
   `filename` if there is one, otherwise `body`, as the spec says. The
   extension is looked up with the `mime` package. No extension, or one of
   another kind, means the file tile. For example, a sticker sent with
   `body: "hee_hee"` failed this check.
2. **`info.mimetype`, if given, is `image/*` or `video/*`**, and the same
   kind as the extension (an `image/png` named `clip.mp4` fails).
3. **`info.thumbnail_info.mimetype`, if given, is `image/*`.**

An `m.sticker` event only needs rules 2 (as `image/*`) and 3.

Which address the file uses (`url`, or `file` when it's encrypted) isn't
part of the choice.

**Captions:** when a message has a caption, the caption is `body` and the
file's name moves to `filename`. Element then shows the caption under the
picture. Whisker sends captions this way, and typeset pictures too, whose
caption is their source.

**Displaying the file:** separately, Element shows only these types inline
(`apps/web/src/utils/blobs.ts`): `image/jpeg`, `image/gif`, `image/png`,
`image/apng`, `image/webp`, `image/avif`, `video/mp4`, `video/webm`,
`video/ogg` and `video/quicktime`.

## What Whisker does

- **Every file Whisker sends is named with an extension for its type.** An
  uploaded file without one gets one (`hee_hee` becomes `hee_hee.png`), as
  do stickers. Hashed names always have one.
- **Stickers go as `m.image`** with their type and a shown size of at most
  256 px.
- **In rooms without encryption,** a sticker saved from an encrypted chat
  goes as a plain copy, unless Settings → Uploads encrypts files in such
  rooms too.
