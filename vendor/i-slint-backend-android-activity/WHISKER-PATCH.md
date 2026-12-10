# Whisker's copy of i-slint-backend-android-activity 1.19.0

This is the crate as published on crates.io, with two changes. The first, in
`javahelper.rs` (`build_dex_class_loader`): the Java helper
(`dev.slint.android.SlintAndroidJavaHelper`) is first looked for with the app's
own class loader, and only loaded the upstream way if it isn't there.

Upstream always loads the helper from bytes inside the native library
(`InMemoryDexClassLoader`, or a file written to the code cache before
Android 8). Hardened systems such as GrapheneOS can refuse apps both kinds of
dynamic code loading, and Whisker then didn't start. Whisker's build puts the
same helper into the APK as `classes.dex` (see `.github/workflows`), where the
app's class loader finds it and nothing is loaded dynamically.

Drop this copy once Slint can use a helper shipped in the APK itself.

The second, in `java/SlintAndroidJavaHelper.java` (`SlintInputView.setText` and
`onCreateInputConnection`): when the app rewrites the text (clears it after
sending, or replaces a word: autocorrect, a :shortcode:), the keyboard is restarted
(`restartInput`) with a fresh editable, and on Android 11+ is given the text
around the cursor when it connects. Upstream only told the keyboard the cursor
had moved, so it kept composing from the old text: a sent message came back at
the start of the next one, autocorrect worked from stale words, and capitals
came up in the middle of words.

What the keyboard sends Slint (text, selection and the word it is composing)
is remembered for 1.5 s. When Slint says one of those back, even an older one
while the keyboard is already further on (as when delete is held down), it is
left alone, and what was sent before it is forgotten (Slint takes them in
order). Anything else is a change on Slint's side. Before, only the text was
compared, so an older state with the same text (the keyboard had just started
composing a word) was taken as Slint's: the box dropped the word, and the
keyboard's next go at it was put in again at the cursor ("yo" + "so" became
"yoso").

Slint keeps a word being composed apart from the text and shows it at the
cursor, so a tap elsewhere while composing moved the word there. Now the word
stays where it was typed, finished, and the cursor goes where the tap was, as
in any Android text box. Whenever Slint has finished the word, or the text
changed under it, the box forgets it too (it kept it, so the keyboard's next
go at that word replaced text where the word had been, not where the cursor
was), and a word Slint still shows as being composed that the keyboard isn't
composing any more is finished on Slint's side.

Deleting and typing by key (a keyboard holding delete sends key presses,
which Slint carries out and says back) is passed on as upstream does, not
restarted: a restart for each one stopped a held key after one character.

## Cursor handle follows scrolling

Slint sends the input-method state (and with it where the cursor handle
goes) only when the text or cursor changes, and judges whether the cursor
can be seen against the text input's parent alone. Text scrolled inside a
Flickable left the handle where it was, drawn over whatever was there now.
`androidwindowadapter.rs` now:

- clips the cursor against every Flickable and clip around the text input
  (`visible_clip`), so a handle whose cursor is scrolled out of view hides;
- after each frame, if the focused text input moved since its state was
  sent (`follow_text_input`), sends the cursor's new place through
  `set_handles` (Java), which moves the handles only: the text and
  selection the keyboard has are left alone, so the typing fixes above
  aren't disturbed.

## The keyboard hears about its own edits

After every edit the keyboard makes, `SlintEditable.update` reports the
cursor and the word being composed back to it (`updateSelection`), as
Android's own text boxes do. Upstream only reported changes made on Slint's
side, so the keyboard guessed where its edits had left things, and its
suggestions suffered.

## The handle is for a tap on the text box

Upstream turns the cursor handle on with every finger down, anywhere, so a
box focused by the app after a tap elsewhere (the composer after signing in)
showed a handle nobody asked for. When a finger lifts outside the focused
text input (and no long-press menu is waiting), the handles are turned off
and, if one was showing, hidden.

## The word being composed stays where the keyboard has it

Slint shows the word a keyboard is composing at its cursor.
`callback_update_text` (`javahelper.rs`) kept the keyboard's cursor, so a
word composed behind the cursor (autocorrect of an earlier word, with the
cursor past the space after it) was put after that space. Said back to the
box, it looked like the cursor had moved, so the word was finished early,
and the keyboard's correction then went in at the wrong place, deleting the
word before it. Slint's cursor now goes to the start of the word while it is
composed (the keyboard's cursor is shown within the word when it's there),
and the real cursor comes back with the finished text.

## The selection menu doesn't flash while the selection is dragged

Upstream rebuilt the Cut/Copy/Paste menu on every selection change
(`showActionMenu` invalidated it and hid it for a moment), so dragging a
selection handle or a finger made it flash on every letter and lag. Now it's
started once, only moved after that, and put away while the selection is
dragged (`setDragging`: a handle held in `InputHandle`, or a finger down in
the window, from `androidwindowadapter.rs`). It comes back once, when the
finger lifts, if there's still a selection.

## A dragged handle stays on the lines in view

`callback_move_cursor_handle` placed the selection end wherever the handle
was, even on a line the text box (a Flickable) only partly showed. The box
scrolled to show that line, which put the next line under the finger, so the
next move scrolled again and the text slid away under the handle. The point
is now kept half a line inside the part of the box that's showing (the text
box clipped by every ancestor that clips): the line there is at least half in
view, so showing the rest moves the text less than half a line and the finger
stays on it. (A line and a half in kept the handle off the first and last
lines of a box a few lines tall.)

## A paste the keyboard marks as one long word is taken as written

Slint sizes a TextInput by its text without the word the keyboard is still
composing. Some keyboards mark a whole paste from another app as that word,
so the message box shrank to one line with the paste still showing, and the
cursor went to the paste's start. `callback_update_text` now commits a
"word" with a space or line break in it, or longer than 64 characters,
instead of showing it as one being composed (a short paste was held that
way too, and broke scrolling and taps in the box as well).

## The message box is Android's own text box

Whisker's message box on phones is an `EditText` (`box()` in the Java
helper, `native_box` in `lib.rs`), not Slint's TextInput: selecting, its
handles and menu, the keyboard and pasting all work as in any other app.
Slint still draws the box's background and border; the app (`NativeBox` in
app.slint, native_box.rs) says where the box is, sets its text and focus, and
hears back what's typed, how tall the text is and whether it's focused.

- It's in a window of its own, `TYPE_APPLICATION` with the activity's token
  (as a dialog is): views in a NativeActivity's own window are never drawn,
  and Android turns text selection off in popup (sub-)windows.
- That window takes the focus only while typing (`FLAG_NOT_FOCUSABLE`
  otherwise), so keys and Back go to Slint as before. Back while typing ends
  the typing and goes on to Slint (`BoxFrame.dispatchKeyEvent`).
- Its selection menu is started in the activity's window (a window that isn't
  the activity's has nowhere to show one: `BoxFrame.startActionModeForChild`).
- Places from Slint are from where the activity's window starts on the screen.

### The message box doesn't jump, and has no magnifier

- The message box's window is a dialog's (no frame, no dimming, its flags set
  as flags: set with the rest of its attributes they didn't take). With
  Android's own top view in it, the Cut / Copy / Paste menu is the box's and
  shows above it; borrowed from the app's window it sat under the box, cut
  off and out of reach. A tap outside the box puts the menu away.
- The window stays one size (as tall as the box gets, and room for the menu
  above it), placed from the app's window's top (from the screen's bottom it
  sat a row low on a phone); only the box takes a finger, set
  through the window's content insets (`addOnComputeInternalInsetsListener`,
  reached by reflection; its touchable region is denied to apps). On phones a
  window changing size showed its old picture for a frame: the text jumped as
  the box grew, shrank, or made room for the menu. Without the insets the
  window is sized to the box, as before.
- Android draws the box itself (its colour, rounded corners and edge while
  typing; Whisker passes the colours and stops drawing its own): drawn apart,
  the box's edge and its text moved a frame apart.
- The text box is only as tall as its text (up to the most Whisker passes, at
  least the box's least), at the window's bottom; its padding is the box's,
  so a finger anywhere in the box reaches the text.
- The height reported back is the text box's own measured height (the hint
  included when empty), less its padding.
- From the activity being paused to its first IME animation after it's
  resumed, the keyboard isn't followed: the keyboard hiding as the app goes
  leaves the message box where it is, and the slide back (which Android plays
  from part-way while the keyboard is already up) sends the insets it ends
  with at once. Followed, the box went down as the app left and slid back up
  from the middle of the keyboard on return. Paused and resumed rather than
  the window's focus: while typing, the focus is in the box's own window. With
  no IME animation within three seconds of resuming, the insets as they are
  are sent.
- The message box's window is see-through (alpha 0) from the activity being
  paused until, after it's resumed, the keyboard has stopped moving (no IME
  animation running and the box not moved for 200 ms, at least 250 ms after
  resuming; two seconds at most). On a phone the box still slid up from the
  bottom on return; not seen until it's in place, it doesn't.
- The text box is turned 0.0001°: Android only shows its magnifier on a text
  box that isn't rotated.

## Files between apps (Pick, Files)

`SlintAndroidJavaHelper.java` also carries Whisker's own Java pieces, declared in
`apps/whisker/manifest.yaml` (xbuild is patched in CI to write providers, an
activity's theme and `<queries>`):

- `Pick`: a see-through activity that asks another app for files
  (`ACTION_GET_CONTENT` through Android's chooser) and hands back open
  descriptors (`pickFromApps`, `awaitPicked`). Whisker reads them into memory.
- `Files`: a content provider serving files from Whisker's memory through
  `openProxyFileDescriptor`, so nothing is written to the phone's storage when a
  file goes to another app. Links end when Whisker says (`end`).
- `fileTargets`, `shareApps`, `appIcon`, `sendTo`: Whisker's own list of apps
  (never people or chats) a file can go to.

## Pictures and files pasted into the message box

Android's message box takes pictures, videos and files as well as text: from
its Paste (on Android 12 and later through a content listener, which also
takes the keyboard's GIFs, stickers and copied images; before 12 by catching
Paste when the clipboard holds a non-text file). Each is opened at once and
its descriptor handed to Whisker (`boxFiles`, `native_box::Handlers::files`),
which reads it into memory and queues it to send. Text pastes as before.
