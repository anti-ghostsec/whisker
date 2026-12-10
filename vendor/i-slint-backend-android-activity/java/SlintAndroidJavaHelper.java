// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

// cSpell:ignore drawables javahelper Spannable tbstart tbend

package dev.slint.android;

import android.animation.ValueAnimator;
import android.app.Activity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.res.Configuration;
import android.content.res.TypedArray;
import android.graphics.Insets;
import android.graphics.PorterDuff;
import android.graphics.Rect;
import android.graphics.drawable.Drawable;
import android.os.Build;
import android.os.SystemClock;
import android.provider.Settings;
import android.text.Editable;
import android.text.Selection;
import android.text.SpannableStringBuilder;
import android.util.Log;
import android.view.ActionMode;
import android.view.Gravity;
import android.view.Menu;
import android.view.MenuItem;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsAnimation;
import android.view.WindowInsetsController;
import android.view.WindowMetrics;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.text.InputType;
import android.text.Layout;
import android.text.TextWatcher;
import android.util.TypedValue;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.PopupWindow;
import android.window.OnBackInvokedDispatcher;
import java.util.List;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.FutureTask;

class InputHandle extends ImageView {
    // The ids that callback_move_cursor_handle in javahelper.rs expects.
    static final int CURSOR = 0;
    static final int SELECTION_START = 1;
    static final int SELECTION_END = 2;

    private final SlintInputView mRootView;
    private final PopupWindow mPopupWindow;
    private final int mId;
    private final int mOffsetX;
    private int mCursorX;
    private int mCursorY;
    private float mPressedX;
    private float mPressedY;

    public InputHandle(SlintInputView rootView, int id) {
        super(rootView.getContext());
        mRootView = rootView;
        mId = id;
        Context ctx = rootView.getContext();
        mPopupWindow = new PopupWindow(ctx, null, android.R.attr.textSelectHandleWindowStyle);
        mPopupWindow.setSplitTouchEnabled(true);
        mPopupWindow.setClippingEnabled(false);
        int attr;
        int offsetQuarters;
        switch (id) {
            case SELECTION_START:
                attr = android.R.attr.textSelectHandleLeft;
                offsetQuarters = 3;
                break;
            case SELECTION_END:
                attr = android.R.attr.textSelectHandleRight;
                offsetQuarters = 1;
                break;
            default:
                attr = android.R.attr.textSelectHandle;
                offsetQuarters = 2;
                break;
        }
        TypedArray a = ctx.getTheme().obtainStyledAttributes(new int[] { attr });
        Drawable drawable = a.getDrawable(0);
        a.recycle();
        int width = drawable.getIntrinsicWidth();
        mOffsetX = offsetQuarters * width / 4;
        mPopupWindow.setWidth(width);
        mPopupWindow.setHeight(drawable.getIntrinsicHeight());
        setImageDrawable(drawable);
        mPopupWindow.setContentView(this);
    }

    @Override
    public boolean onTouchEvent(MotionEvent ev) {
        switch (ev.getActionMasked()) {
            case MotionEvent.ACTION_DOWN:
                mPressedX = ev.getRawX() - mCursorX;
                mPressedY = ev.getRawY() - mCursorY;
                // Whisker: the menu is put away while a handle is dragged and
                // comes back once, when it's let go (see `setDragging`).
                mRootView.setDragging(true);
                break;
            case MotionEvent.ACTION_MOVE:
                SlintAndroidJavaHelper.moveCursorHandle(mId, Math.round(ev.getRawX() - mPressedX),
                        Math.round(ev.getRawY() - mPressedY));
                break;
            case MotionEvent.ACTION_UP:
            case MotionEvent.ACTION_CANCEL:
                mRootView.setDragging(false);
                break;
        }
        return true;
    }

    public void setPosition(int x, int y) {
        mCursorX = x;
        mCursorY = y;
        x -= mOffsetX;

        if (mPopupWindow.isShowing()) {
            mPopupWindow.update(x, y, -1, -1);
        } else {
            mPopupWindow.showAtLocation(mRootView, Gravity.NO_GRAVITY, x, y);
        }
    }

    public void hide() {
        mPopupWindow.dismiss();
    }

    public boolean isShowing() {
        return mPopupWindow.isShowing();
    }

    public void setHandleColor(int color) {
        // ImageView mutates the drawable before applying the filter, so other drawables
        // of the same resource keep their color.
        setColorFilter(color, PorterDuff.Mode.SRC_IN);
    }
}

class SlintInputView extends View {
    private String mText = "";
    private int mCursorPosition = 0;
    private int mAnchorPosition = 0;
    private int mInputType = EditorInfo.TYPE_CLASS_TEXT;
    private int mInBatch = 0;
    private boolean mPending = false;
    private boolean mHasPreedit = false;
    private SlintEditable mEditable;
    // Whisker: what the keyboard made (text, selection and the word it's
    // composing), sent to Slint in the last moment, oldest first. Slint says
    // each back once it has caught up; one of these coming back is never
    // the app's own change (see setText).
    private static final class Sent {
        final String text;
        final int selStart, selEnd, composeStart, composeEnd;
        final long at;

        Sent(String text, int selStart, int selEnd, int composeStart, int composeEnd, long at) {
            this.text = text;
            this.selStart = selStart;
            this.selEnd = selEnd;
            this.composeStart = composeStart;
            this.composeEnd = composeEnd;
            this.at = at;
        }
    }

    private final java.util.ArrayDeque<Sent> mSent = new java.util.ArrayDeque<>();
    private static final long ECHO_MS = 1500;
    private static final int ECHO_KEEP = 32;

    private void rememberSent(String text, int a, int b, int composeStart, int composeEnd) {
        long now = android.os.SystemClock.uptimeMillis();
        if (composeStart >= composeEnd) {
            composeStart = -1;
            composeEnd = -1;
        }
        mSent.addLast(new Sent(text, Math.min(a, b), Math.max(a, b), composeStart, composeEnd, now));
        while (mSent.size() > ECHO_KEEP || now - mSent.peekFirst().at > ECHO_MS) {
            mSent.pollFirst();
        }
    }

    // Whether Slint is only saying back something the keyboard sent: the
    // same text and composing word, and (with no word being composed) the
    // same selection. (While composing, Slint puts the cursor at the word's
    // end, wherever the keyboard had it.) What was sent before it can't
    // come back any more: Slint takes them in order.
    private boolean echo(String text, int selStart, int selEnd, int composeStart, int composeEnd) {
        long now = android.os.SystemClock.uptimeMillis();
        int skip = 0;
        for (Sent s : mSent) {
            if (now - s.at <= ECHO_MS && s.text.equals(text) && s.composeStart == composeStart
                    && s.composeEnd == composeEnd
                    && (composeStart >= 0 || (s.selStart == selStart && s.selEnd == selEnd))) {
                for (int i = 0; i < skip; i++) {
                    mSent.pollFirst();
                }
                return true;
            }
            skip++;
        }
        return false;
    }

    private InputHandle mCursorHandle;
    private InputHandle mLeftHandle;
    private InputHandle mRightHandle;
    private Integer mHandleColor;
    private final Rect mSelectionRect = new Rect();
    private ActionMode mCurrentActionMode;
    private boolean mActionMenuDeferred = false;
    // Whisker: a selection handle or a finger is dragging the selection.
    private boolean mDragging = false;

    // The ids that callback_popup_menu_action in javahelper.rs expects.
    private static final int MENU_CUT = 0;
    private static final int MENU_COPY = 1;
    private static final int MENU_PASTE = 2;
    private static final int MENU_SELECT_ALL = 3;

    private class SlintEditable extends SpannableStringBuilder {
        public SlintEditable() {
            super(mText);
        }

        @Override
        public SpannableStringBuilder replace(int start, int end, CharSequence tb, int tbstart, int tbend) {
            super.replace(start, end, tb, tbstart, tbend);
            hideCursor();
            if (mInBatch == 0) {
                update();
            } else {
                mPending = true;
            }
            return this;
        }

        public void update() {
            mPending = false;
            mText = toString();
            mCursorPosition = Selection.getSelectionStart(this);
            mAnchorPosition = Selection.getSelectionEnd(this);
            int composingStart = BaseInputConnection.getComposingSpanStart(this);
            int composingEnd = BaseInputConnection.getComposingSpanEnd(this);
            mHasPreedit = composingStart != composingEnd;
            rememberSent(mText, mCursorPosition, mAnchorPosition, composingStart, composingEnd);
            SlintAndroidJavaHelper.updateText(mText, mCursorPosition, mAnchorPosition, composingStart, composingEnd);
            // Whisker: the keyboard is told where its own edit left the
            // cursor and the word it's composing, as Android's own text boxes
            // do after every edit. It wasn't (only Slint's own changes were
            // reported), so the keyboard worked from where it guessed things
            // were: its suggestions were for the wrong piece of the word or
            // none at all, and it learned little of what was typed.
            getContext().getSystemService(InputMethodManager.class).updateSelection(SlintInputView.this,
                    mCursorPosition, mAnchorPosition, composingStart, composingEnd);
        }

        public void updateSelection() {
            int cursorPosition = Selection.getSelectionStart(this);
            int anchorPosition = Selection.getSelectionEnd(this);
            int composingStart = BaseInputConnection.getComposingSpanStart(this);
            int composingEnd = BaseInputConnection.getComposingSpanEnd(this);
            boolean hasPreedit = composingStart != composingEnd;
            if (cursorPosition == mCursorPosition && anchorPosition == mAnchorPosition
                    && hasPreedit == mHasPreedit) {
                return;
            }
            // finishComposingText() drops the composing span without a replace(), so the preedit
            // that Slint still shows is only cleared by a full update.
            if (mHasPreedit || hasPreedit) {
                update();
            } else {
                mCursorPosition = cursorPosition;
                mAnchorPosition = anchorPosition;
                rememberSent(mText, cursorPosition, anchorPosition, -1, -1);
                SlintAndroidJavaHelper.updateSelection(cursorPosition, anchorPosition);
            }
            getContext().getSystemService(InputMethodManager.class).updateSelection(SlintInputView.this,
                    cursorPosition, anchorPosition, composingStart, composingEnd);
        }
    }

    public SlintInputView(Context context) {
        super(context);
        setFocusable(true);
        setFocusableInTouchMode(true);
        mEditable = new SlintEditable();
    }

    @Override
    public boolean onCheckIsTextEditor() {
        return true;
    }

    @Override
    public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
        outAttrs.inputType = mInputType;
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI;
        outAttrs.initialSelStart = mCursorPosition;
        outAttrs.initialSelEnd = mAnchorPosition;
        // Whisker: the keyboard starts from the real text around the cursor
        // (for its capitals and suggestions), not from what it last saw.
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            outAttrs.setInitialSurroundingText(mEditable);
        }
        return new BaseInputConnection(this, true) {
            @Override
            public Editable getEditable() {
                return mEditable;
            }

            @Override
            public boolean beginBatchEdit() {
                mInBatch += 1;
                return super.beginBatchEdit();
            }

            @Override
            public boolean endBatchEdit() {
                mInBatch -= 1;
                if (mInBatch == 0) {
                    if (mPending) {
                        mEditable.update();
                    } else {
                        mEditable.updateSelection();
                    }
                }
                return super.endBatchEdit();
            }

            @Override
            public boolean setSelection(int start, int end) {
                boolean result = super.setSelection(start, end);
                if (mInBatch == 0) {
                    mEditable.updateSelection();
                }
                return result;
            }
        };
    }

    public void setText(String text, int cursorPosition, int anchorPosition, int preeditStart, int preeditEnd,
            int inputType) {
        InputMethodManager imm = getContext().getSystemService(InputMethodManager.class);
        boolean typeChanged = mInputType != inputType;
        if (preeditStart >= preeditEnd) {
            preeditStart = -1;
            preeditEnd = -1;
        }
        // Whisker: Slint saying back what the keyboard sent, maybe while the
        // keyboard is already further on. The keyboard's newer state stands:
        // taking an older one back put deleted text back and made the
        // keyboard compose a word that was no longer there.
        if (!typeChanged && echo(text, cursorPosition, anchorPosition, preeditStart, preeditEnd)) {
            return;
        }
        // Anything else is a change on Slint's side; what was sent before it
        // won't come back.
        mSent.clear();
        boolean textChanged = !mText.equals(text);
        int ourStart = BaseInputConnection.getComposingSpanStart(mEditable);
        int ourEnd = BaseInputConnection.getComposingSpanEnd(mEditable);
        if (ourStart >= ourEnd) {
            ourStart = -1;
            ourEnd = -1;
        }

        // Whisker: a tap moved the cursor while the keyboard was composing a
        // word. Slint keeps that word apart from the text and shows it at the
        // cursor, so the word jumped to where the tap was (and the keyboard,
        // still composing it, went on there). As in any Android text box, the
        // word stays where it was typed instead, finished, and the cursor
        // goes where the tap was.
        if (!typeChanged && textChanged && preeditStart >= 0 && ourStart >= 0 && preeditStart != ourStart
                && preeditEnd - preeditStart == ourEnd - ourStart && preeditEnd <= text.length()
                && ourEnd <= mText.length()) {
            String word = mText.substring(ourStart, ourEnd);
            String rest = mText.substring(0, ourStart) + mText.substring(ourEnd);
            if (text.substring(preeditStart, preeditEnd).equals(word)
                    && (text.substring(0, preeditStart) + text.substring(preeditEnd)).equals(rest)) {
                int len = ourEnd - ourStart;
                int c = moveOut(cursorPosition, preeditStart, preeditEnd, ourStart, len);
                int a = moveOut(anchorPosition, preeditStart, preeditEnd, ourStart, len);
                mInputType = inputType;
                mInBatch += 1;
                try {
                    BaseInputConnection.removeComposingSpans(mEditable);
                    Selection.setSelection(mEditable, c, a);
                } finally {
                    mInBatch -= 1;
                    mPending = false;
                }
                mEditable.update();
                imm.updateSelection(this, c, a, -1, -1);
                return;
            }
        }

        boolean selectionChanged = mCursorPosition != cursorPosition || mAnchorPosition != anchorPosition;
        boolean rewritten = textChanged && rewrittenByApp(mText, text);
        // The keyboard's word isn't where Slint has one (Slint finished it,
        // or the text changed under it).
        boolean composeLost = ourStart >= 0 && (ourStart != preeditStart || ourEnd != preeditEnd || textChanged);

        mText = text;
        mCursorPosition = cursorPosition;
        mAnchorPosition = anchorPosition;
        mInputType = inputType;

        // Whisker: the app rewrote the text (cleared it after a message was
        // sent, or replaced a word: autocorrect, a :shortcode:). Only telling
        // the keyboard the cursor moved left it with its old idea of the text
        // and of the word it was composing: the sent message came back at the
        // start of the next one, autocorrect "fixed" words from it, and
        // capitals came up mid-word. Starting the keyboard over drops that.
        // Deleting and typing by key (what a keyboard does while delete is
        // held) is only passed on, as before: restarting the keyboard for
        // each one stopped the held key after one character.
        if (typeChanged || rewritten) {
            mEditable = new SlintEditable();
            Selection.setSelection(mEditable, cursorPosition, anchorPosition);
            imm.restartInput(this);
        } else if (textChanged || selectionChanged || composeLost) {
            mInBatch += 1;
            try {
                if (textChanged) {
                    mEditable.replace(0, mEditable.length(), text);
                }
                // Whisker: the keyboard is told it has no word in progress
                // any more, and the box forgets it too. The box kept it, so
                // the keyboard's next go at that word replaced text where the
                // word had been, not where the cursor was.
                if (composeLost) {
                    BaseInputConnection.removeComposingSpans(mEditable);
                }
                if (Selection.getSelectionStart(mEditable) != cursorPosition
                        || Selection.getSelectionEnd(mEditable) != anchorPosition) {
                    Selection.setSelection(mEditable, cursorPosition, anchorPosition);
                }
            } finally {
                mInBatch -= 1;
                mPending = false;
            }
            imm.updateSelection(this, cursorPosition, anchorPosition,
                    BaseInputConnection.getComposingSpanStart(mEditable),
                    BaseInputConnection.getComposingSpanEnd(mEditable));
        }
        int nowStart = BaseInputConnection.getComposingSpanStart(mEditable);
        int nowEnd = BaseInputConnection.getComposingSpanEnd(mEditable);
        mHasPreedit = nowStart >= 0 && nowStart < nowEnd;
        // Whisker: Slint still shows a word as being composed that the
        // keyboard isn't composing: it's finished on Slint's side too, so it
        // can't jump to the cursor later.
        if (preeditStart >= 0 && (nowStart != preeditStart || nowEnd != preeditEnd)) {
            mEditable.update();
        }
    }

    // Whisker: a place in Slint's text (with its composing word at
    // `preeditStart..preeditEnd`) as a place in the box's text, which has
    // that word at `ourStart` instead.
    private static int moveOut(int pos, int preeditStart, int preeditEnd, int ourStart, int len) {
        int bare = pos <= preeditStart ? pos : (pos >= preeditEnd ? pos - len : preeditStart);
        return bare <= ourStart ? bare : bare + len;
    }

    // Whisker: whether going from `before` to `after` is the app rewriting
    // the text rather than a key doing its job: the text emptied, or a
    // piece replaced by something else. Deleting a piece, or putting in a
    // few characters (a hardware key), is what keys do.
    private static boolean rewrittenByApp(String before, String after) {
        if (after.isEmpty()) {
            return !before.isEmpty();
        }
        int start = 0;
        int max = Math.min(before.length(), after.length());
        while (start < max && before.charAt(start) == after.charAt(start)) {
            start++;
        }
        int end = 0;
        while (end < max - start
                && before.charAt(before.length() - 1 - end) == after.charAt(after.length() - 1 - end)) {
            end++;
        }
        int removed = before.length() - start - end;
        int added = after.length() - start - end;
        if (added == 0) {
            return false;
        }
        if (removed == 0 && added <= 4) {
            return false;
        }
        return true;
    }

    @Override
    protected void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        SlintAndroidJavaHelper.setNightMode(newConfig.uiMode & Configuration.UI_MODE_NIGHT_MASK);
        SlintAndroidJavaHelper.setFontScale(newConfig.fontScale);
    }

    private InputHandle updateHandle(InputHandle handle, int id, int x, int y) {
        if (x == -1) {
            hideHandle(handle);
            return handle;
        }
        if (handle == null) {
            handle = new InputHandle(this, id);
            if (mHandleColor != null) {
                handle.setHandleColor(mHandleColor);
            }
        }
        handle.setPosition(x, y);
        return handle;
    }

    private static void hideHandle(InputHandle handle) {
        if (handle != null) {
            handle.hide();
        }
    }

    public void hideCursor() {
        setCursorPos(0, 0, 0, 0, 0, 0);
    }

    // numHandles: 0=hidden, 1=cursor handle, 2=selection handles
    public void setCursorPos(int leftX, int leftY, int rightX, int rightY, int cursorHeight, int numHandles) {
        int handleHeight = 0;
        if (numHandles == 1) {
            hideHandle(mLeftHandle);
            hideHandle(mRightHandle);
            mCursorHandle = updateHandle(mCursorHandle, InputHandle.CURSOR, leftX, leftY);
            if (leftX != -1) {
                handleHeight = mCursorHandle.getHeight();
            }
        } else if (numHandles == 2) {
            hideHandle(mCursorHandle);
            mLeftHandle = updateHandle(mLeftHandle, InputHandle.SELECTION_START, leftX, leftY);
            if (leftX != -1) {
                handleHeight = mLeftHandle.getHeight();
            }
            mRightHandle = updateHandle(mRightHandle, InputHandle.SELECTION_END, rightX, rightY);
            if (rightX != -1) {
                handleHeight = mRightHandle.getHeight();
            }
            // Whisker: only started here, not again on every change: each
            // time it was rebuilt and hidden for a moment, so dragging the
            // selection made the menu flash on every letter and lag. While
            // the selection is dragged it waits for the finger to lift.
            if (!mActionMenuDeferred && !mDragging && mCurrentActionMode == null) {
                showActionMenu();
            }
        } else {
            if (mCursorHandle != null) {
                handleHeight = mCursorHandle.getHeight();
            }
            hideHandle(mCursorHandle);
            hideHandle(mLeftHandle);
            hideHandle(mRightHandle);
            finishActionMenu();
        }

        mSelectionRect.set(Math.min(leftX, rightX), Math.min(leftY, rightY) - cursorHeight,
                Math.max(leftX, rightX), Math.max(leftY, rightY) + handleHeight);
        if (mCurrentActionMode != null) {
            mCurrentActionMode.invalidateContentRect();
        }
    }

    public void setHandleColor(int color) {
        mHandleColor = color;
        for (InputHandle handle : new InputHandle[] { mCursorHandle, mLeftHandle, mRightHandle }) {
            if (handle != null) {
                handle.setHandleColor(color);
            }
        }
    }

    public void showActionMenu() {
        if (mCurrentActionMode != null) {
            mCurrentActionMode.invalidate();
            mCurrentActionMode.invalidateContentRect();
            return;
        }
        ActionMode.Callback2 action = new ActionMode.Callback2() {
            @Override
            public boolean onCreateActionMode(ActionMode mode, Menu menu) {
                mode.setTitle(null);
                mode.setSubtitle(null);
                mode.setTitleOptionalHint(true);
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                    menu.setGroupDividerEnabled(true);
                }

                final TypedArray a = getContext().obtainStyledAttributes(new int[] {
                        android.R.attr.actionModeCutDrawable,
                        android.R.attr.actionModeCopyDrawable,
                        android.R.attr.actionModePasteDrawable,
                        android.R.attr.actionModeSelectAllDrawable,
                });

                menu.add(Menu.FIRST, MENU_CUT, 0, android.R.string.cut)
                        .setAlphabeticShortcut('x')
                        .setIcon(a.getDrawable(0));
                menu.add(Menu.FIRST, MENU_COPY, 1, android.R.string.copy)
                        .setAlphabeticShortcut('c')
                        .setIcon(a.getDrawable(1));
                menu.add(Menu.FIRST, MENU_PASTE, 2, android.R.string.paste)
                        .setAlphabeticShortcut('v')
                        .setIcon(a.getDrawable(2));
                menu.add(Menu.FIRST, MENU_SELECT_ALL, 3, android.R.string.selectAll)
                        .setAlphabeticShortcut('a')
                        .setIcon(a.getDrawable(3));

                a.recycle();

                return true;
            }

            @Override
            public boolean onPrepareActionMode(ActionMode mode, Menu menu) {
                int selectionStart = Selection.getSelectionStart(mEditable);
                int selectionEnd = Selection.getSelectionEnd(mEditable);
                int start = Math.min(selectionStart, selectionEnd);
                int end = Math.max(selectionStart, selectionEnd);
                boolean hasSelection = start >= 0 && start != end;
                boolean editable = (mInputType & EditorInfo.TYPE_MASK_CLASS) != EditorInfo.TYPE_NULL;
                boolean password = (mInputType & EditorInfo.TYPE_MASK_VARIATION)
                        == EditorInfo.TYPE_TEXT_VARIATION_PASSWORD;
                ClipboardManager clipboard = getContext().getSystemService(ClipboardManager.class);
                menu.findItem(MENU_CUT).setVisible(hasSelection && editable && !password);
                menu.findItem(MENU_COPY).setVisible(hasSelection && !password);
                menu.findItem(MENU_PASTE).setVisible(editable && clipboard.hasPrimaryClip());
                menu.findItem(MENU_SELECT_ALL).setVisible(start > 0 || end < mEditable.length());
                return true;
            }

            @Override
            public boolean onActionItemClicked(ActionMode mode, MenuItem item) {
                SlintAndroidJavaHelper.popupMenuAction(item.getItemId());
                mode.finish();
                return true;
            }

            @Override
            public void onDestroyActionMode(ActionMode action) {
                mCurrentActionMode = null;
            }

            // Introduced in API level 23
            @Override
            public void onGetContentRect(ActionMode mode, View view, Rect outRect) {
                // The selection rect is in window coordinates, Android expects it relative to the
                // view, which sits below the status bar unless the window is edge-to-edge.
                int[] location = new int[2];
                view.getLocationInWindow(location);
                outRect.set(mSelectionRect);
                outRect.offset(-location[0], -location[1]);
            }
        };
        mCurrentActionMode = startActionMode(action, ActionMode.TYPE_FLOATING);
    }

    void deferActionMenu(boolean deferred) {
        mActionMenuDeferred = deferred;
        if (deferred) {
            finishActionMenu();
        }
    }

    // Whisker: the selection is being dragged (a handle, or a finger in the
    // text): the menu is put away, and shown once when it ends, if there's
    // still a selection.
    void setDragging(boolean dragging) {
        if (dragging == mDragging) {
            return;
        }
        mDragging = dragging;
        if (dragging) {
            finishActionMenu();
        } else if (!mActionMenuDeferred && mLeftHandle != null && mLeftHandle.isShowing()) {
            showActionMenu();
        }
    }

    void finishActionMenu() {
        if (mCurrentActionMode != null) {
            mCurrentActionMode.finish();
            mCurrentActionMode = null;
        }
    }
}

// Whisker: holds the message box in its window (see SlintAndroidJavaHelper's
// box). A text box in a popup window can't start its selection menu (Cut,
// Copy, Paste…): the popup has nowhere to show one, so a long press didn't
// select. The app's own window shows it, placed by the box.
class BoxFrame extends FrameLayout {
    private final Activity mActivity;

    // Back while typing (with the keyboard already down).
    Runnable mOnBack;

    // The text box is measured free of this frame's height (its own most
    // height caps it): while the window is still a line short, the new line
    // waits below the edge instead of the text box scrolling.
    @Override
    protected void onMeasure(int widthSpec, int heightSpec) {
        int w = MeasureSpec.getSize(widthSpec);
        int h = MeasureSpec.getSize(heightSpec);
        for (int i = 0; i < getChildCount(); i++) {
            getChildAt(i).measure(MeasureSpec.makeMeasureSpec(w, MeasureSpec.EXACTLY),
                    MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED));
        }
        setMeasuredDimension(w, h);
    }

    BoxFrame(Activity activity) {
        super(activity);
        mActivity = activity;
    }

    // Room above the box while the Cut / Copy / Paste menu is up (Android
    // keeps the menu inside the box's window, and a box a line or three
    // tall has no room above the words for it): told when it comes and goes.
    java.util.function.Consumer<Boolean> mOnMenu;
    int mMenuRoom;
    private ActionMode mMenu;

    void endMenu() {
        if (mMenu != null) {
            mMenu.finish();
        }
    }

    void menuMoved() {
        if (mMenu != null) {
            mMenu.invalidateContentRect();
        }
    }

    @Override
    public ActionMode startActionModeForChild(View originalView, ActionMode.Callback callback, int type) {
        if (type != ActionMode.TYPE_FLOATING) {
            return super.startActionModeForChild(originalView, callback, type);
        }
        ActionMode.Callback2 wrapped = new ActionMode.Callback2() {
            @Override
            public boolean onCreateActionMode(ActionMode mode, android.view.Menu menu) {
                boolean made = callback.onCreateActionMode(mode, menu);
                if (made) {
                    mMenu = mode;
                    if (mOnMenu != null) {
                        mOnMenu.accept(true);
                    }
                }
                return made;
            }

            @Override
            public boolean onPrepareActionMode(ActionMode mode, android.view.Menu menu) {
                return callback.onPrepareActionMode(mode, menu);
            }

            @Override
            public boolean onActionItemClicked(ActionMode mode, android.view.MenuItem item) {
                return callback.onActionItemClicked(mode, item);
            }

            @Override
            public void onDestroyActionMode(ActionMode mode) {
                callback.onDestroyActionMode(mode);
                if (mMenu == mode) {
                    mMenu = null;
                    if (mOnMenu != null) {
                        mOnMenu.accept(false);
                    }
                }
            }

            @Override
            public void onGetContentRect(ActionMode mode, View view, android.graphics.Rect outRect) {
                if (callback instanceof ActionMode.Callback2) {
                    ((ActionMode.Callback2) callback).onGetContentRect(mode, view, outRect);
                } else {
                    super.onGetContentRect(mode, view, outRect);
                }
            }
        };
        return super.startActionModeForChild(originalView, wrapped, type);
    }

    // A tap in the room above the box (empty while the menu is up) puts the
    // menu away, as a tap anywhere else outside it does.
    @Override
    public boolean onInterceptTouchEvent(android.view.MotionEvent ev) {
        if (ev.getActionMasked() == android.view.MotionEvent.ACTION_DOWN && mMenu != null
                && getChildCount() > 0 && ev.getY() < getChildAt(0).getTop()) {
            mMenu.finish();
            return true;
        }
        return super.onInterceptTouchEvent(ev);
    }

    @Override
    public boolean dispatchKeyEvent(android.view.KeyEvent event) {
        if (event.getKeyCode() == android.view.KeyEvent.KEYCODE_BACK && mOnBack != null) {
            if (event.getAction() == android.view.KeyEvent.ACTION_UP && !event.isCanceled()) {
                mOnBack.run();
            }
            return true;
        }
        return super.dispatchKeyEvent(event);
    }
}

public class SlintAndroidJavaHelper {
    private final Activity mActivity;
    private final SlintInputView mInputView;
    // Whisker: when the app last came back (resumed), and whether the
    // keyboard's slide is being skipped.
    private long mFocusedAt;
    private boolean mSkipSlide;
    // Whisker: the app was away (paused) and the keyboard hasn't
    // come back yet: its slide back is skipped.
    private boolean mAway;
    // Whisker: between paused and resumed, when the keyboard isn't followed.
    private boolean mPaused;
    // Whisker: the message box is see-through from the app being paused until
    // the keyboard has settled after it's back: some phones still slid it
    // into place (from the bottom) whatever was sent, and a box not seen
    // moving doesn't slide.
    private boolean mBoxVeiled;
    private boolean mImeMoving;
    private long mLastBoxMove;
    private final Runnable mUnveil = new Runnable() {
        @Override
        public void run() {
            if (!mBoxVeiled || mPaused) {
                return;
            }
            long now = SystemClock.uptimeMillis();
            long back = now - mFocusedAt;
            if (back >= 2000 || (back >= 250 && !mImeMoving && now - mLastBoxMove >= 200)) {
                mBoxVeiled = false;
                boxLayout();
            } else {
                mBoxFrame.postDelayed(this, 50);
            }
        }
    };

    public SlintAndroidJavaHelper(Activity activity) {
        mActivity = activity;
        mInputView = new SlintInputView(activity);
        mActivity.runOnUiThread(this::attachInputView);
    }

    private void attachInputView() {
        FrameLayout.LayoutParams params = new FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT);
        mActivity.addContentView(mInputView, params);
        View rootView = rootView();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            rootView.setOnApplyWindowInsetsListener((v, insets) -> mPaused ? insets : dispatchInsets(insets));
            // Attach the IME animation callback to the input view rather than the
            // decor root: some OEM ROMs fail to render the IME surface when an
            // animation callback is installed on the window's root view.
            // Whisker: coming back from another app, Android puts the keyboard
            // back at once but still plays its slide from part-way; followed,
            // the message box slid up from the middle of the keyboard. While
            // the app is away (paused) the keyboard isn't followed at all (it
            // hides as the app goes, and the box went down with it, to slide
            // back up on return), and its first slide after coming back isn't
            // either: the box goes straight to where that slide ends.
            // Paused and resumed, not the window's focus: while typing, the
            // focus is in the message box's own window, so the app's window
            // neither lost nor got it back.
            mActivity.getApplication().registerActivityLifecycleCallbacks(
                    new android.app.Application.ActivityLifecycleCallbacks() {
                        @Override
                        public void onActivityPaused(Activity a) {
                            if (a == mActivity) {
                                mPaused = true;
                                mAway = true;
                                mBoxVeiled = true;
                                boxLayout();
                            }
                        }

                        @Override
                        public void onActivityResumed(Activity a) {
                            if (a != mActivity) {
                                return;
                            }
                            mPaused = false;
                            mFocusedAt = SystemClock.uptimeMillis();
                            if (mBoxFrame != null) {
                                mBoxFrame.removeCallbacks(mUnveil);
                                mBoxFrame.postDelayed(mUnveil, 250);
                            }
                            // No slide came back with the window: the keyboard's
                            // place as it is now.
                            rootView.postDelayed(() -> {
                                if (mAway && !mPaused && !mSkipSlide
                                        && SystemClock.uptimeMillis() - mFocusedAt >= 3000) {
                                    mAway = false;
                                    WindowInsets now = rootView.getRootWindowInsets();
                                    if (now != null) {
                                        dispatchInsets(now);
                                    }
                                }
                            }, 3000);
                        }

                        @Override public void onActivityCreated(Activity a, android.os.Bundle b) {}
                        @Override public void onActivityStarted(Activity a) {}
                        @Override public void onActivityStopped(Activity a) {}
                        @Override public void onActivitySaveInstanceState(Activity a, android.os.Bundle b) {}
                        @Override public void onActivityDestroyed(Activity a) {}
                    });
            mInputView.setWindowInsetsAnimationCallback(
                    new WindowInsetsAnimation.Callback(
                            WindowInsetsAnimation.Callback.DISPATCH_MODE_CONTINUE_ON_SUBTREE) {
                        @Override
                        public WindowInsetsAnimation.Bounds onStart(WindowInsetsAnimation animation,
                                WindowInsetsAnimation.Bounds bounds) {
                            if ((animation.getTypeMask() & WindowInsets.Type.ime()) != 0) {
                                mImeMoving = true;
                                mSkipSlide = mAway;
                                // Slides while away (the keyboard hiding as the app
                                // goes) are skipped without a word; the first one
                                // back goes straight to its end.
                                if (mPaused) {
                                    return bounds;
                                }
                                mAway = false;
                                if (mSkipSlide) {
                                    // Straight to the end: the keyboard fully up if
                                    // it's coming up (some phones still give its
                                    // part-way place as the window's insets here).
                                    WindowInsets now = rootView.getRootWindowInsets();
                                    if (now != null) {
                                        boolean up = now.isVisible(WindowInsets.Type.ime());
                                        int bottom = up ? Math.max(bounds.getUpperBound().bottom,
                                                now.getInsets(WindowInsets.Type.ime()).bottom) : 0;
                                        sendKeyboard(bottom);
                                    }
                                }
                            }
                            return bounds;
                        }

                        @Override
                        public WindowInsets onProgress(WindowInsets insets,
                                List<WindowInsetsAnimation> runningAnimations) {
                            return mSkipSlide ? insets : dispatchInsets(insets);
                        }

                        @Override
                        public void onEnd(WindowInsetsAnimation animation) {
                            if ((animation.getTypeMask() & WindowInsets.Type.ime()) != 0) {
                                mImeMoving = false;
                            }
                            if (mSkipSlide && (animation.getTypeMask() & WindowInsets.Type.ime()) != 0) {
                                mSkipSlide = false;
                                if (mPaused) {
                                    return;
                                }
                                WindowInsets now = rootView.getRootWindowInsets();
                                if (now != null) {
                                    dispatchInsets(now);
                                }
                            }
                        }
                    });
        } else {
            rootView.getViewTreeObserver().addOnGlobalLayoutListener(this::dispatchLayoutInsets);
        }
        // On API 34+, Back arrives via OnBackInvokedDispatcher; forward
        // it into Slint's key-event pipeline.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            mActivity.getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    OnBackInvokedDispatcher.PRIORITY_DEFAULT, SlintAndroidJavaHelper::onBackInvoked);
        }
    }

    private View rootView() {
        return mActivity.getWindow().getDecorView().getRootView();
    }

    private static void sendInsets(Rect window, Rect safeArea, Rect keyboard) {
        setInsets(
                window.top, window.left, window.bottom, window.right,
                safeArea.top, safeArea.left, safeArea.bottom, safeArea.right,
                keyboard.top, keyboard.left, keyboard.bottom, keyboard.right);
    }

    private static Rect safeArea(WindowInsets insets) {
        Insets safeArea = Insets.max(
                insets.getInsets(WindowInsets.Type.systemBars()),
                insets.getInsets(WindowInsets.Type.displayCutout()));
        return new Rect(safeArea.left, safeArea.top, safeArea.right, safeArea.bottom);
    }

    private WindowInsets dispatchInsets(WindowInsets insets) {
        // The listener-supplied `insets` reflects what reaches the decor view
        // AFTER any ancestor has consumed insets, so in edge-to-edge mode the
        // system bars and the display cutout often arrive as zero. Read those
        // from the WindowManager instead, which always returns the unconsumed
        // values. The IME inset still comes from the listener stream so
        // keyboard show/hide animates.
        WindowMetrics metrics = mActivity.getWindowManager().getCurrentWindowMetrics();
        Insets keyboard = insets.getInsets(WindowInsets.Type.ime());
        sendInsets(metrics.getBounds(), safeArea(metrics.getWindowInsets()),
                new Rect(keyboard.left, keyboard.top, keyboard.right, keyboard.bottom));
        return insets;
    }

    // Whisker: the window's insets with the keyboard `bottom` high.
    private void sendKeyboard(int bottom) {
        WindowMetrics metrics = mActivity.getWindowManager().getCurrentWindowMetrics();
        sendInsets(metrics.getBounds(), safeArea(metrics.getWindowInsets()), new Rect(0, 0, 0, bottom));
    }

    private void dispatchLayoutInsets() {
        Rect windowRect = get_view_rect();
        Rect safeArea = get_safe_area();

        // This is only an approximation, because SDK level < 30 doesn't provide
        // a way to get the keyboard area directly.
        Rect visibleRect = new Rect();
        rootView().getWindowVisibleDisplayFrame(visibleRect);
        int top = windowRect.top - visibleRect.top;
        int left = windowRect.left - visibleRect.left;
        int bottom = windowRect.bottom - visibleRect.bottom;
        int right = windowRect.right - visibleRect.right;

        // only take the largest value (it's probably always going to be bottom)
        Rect keyboard = new Rect();
        if (bottom >= Math.max(left, Math.max(top, right))) {
            keyboard.bottom = bottom;
        } else if (left >= Math.max(top, right)) {
            keyboard.left = left;
        } else if (top >= right) {
            keyboard.top = top;
        } else {
            keyboard.right = right;
        }

        sendInsets(windowRect, safeArea, keyboard);
    }

    public void show_keyboard() {
        mActivity.runOnUiThread(() -> {
            mInputView.requestFocus();
            mActivity.getSystemService(InputMethodManager.class).showSoftInput(mInputView, 0);
        });
    }

    public void hide_keyboard() {
        mActivity.runOnUiThread(() -> {
            mActivity.getSystemService(InputMethodManager.class)
                    .hideSoftInputFromWindow(mInputView.getWindowToken(), 0);
            mInputView.clearFocus();
            mInputView.hideCursor();
        });
    }

    // Called from Rust when an OnBackInvokedCallback fires and Slint's key
    // dispatch reports the Back key as unhandled — preserves the legacy
    // Back-closes-the-activity default.
    public void finish_activity() {
        mActivity.runOnUiThread(mActivity::finish);
    }

    // Whisker: the message box is Android's own text box, laid over the one
    // Slint draws (which draws only its background and border). Selection,
    // its handles and menu, the keyboard and pasting all behave as in any
    // other app. Rust places it, styles it and sets its text; it says back
    // what's typed, how tall the text is, and whether it has the focus.
    private EditText mBox;
    // The box is in a window of its own (as the selection handles are):
    // views in the activity's own window are never drawn, Slint draws all
    // of it. It takes the focus (and the keyboard) only while typing, so
    // the rest of the time keys and Back go to Slint as before.
    // In a window of the app's own (as a dialog is), not a popup: Android
    // turns text selection off in popups ("TextView does not support text
    // selection"), so a long press selected nothing.
    private BoxFrame mBoxFrame;
    // The box's window is a dialog's (with no frame, dimming or focus of
    // its own): a window with Android's own top view, so the Cut / Copy /
    // Paste menu is the box's and shows above it. Borrowed from the app's
    // window, the menu sat under the box, cut off and out of reach.
    private android.app.Dialog mBoxDialog;
    private boolean mBoxMenuUp;
    private boolean mBoxShowing;
    private boolean mBoxFocusable;
    // Whether the window takes a finger only on the box (Android's own way
    // for this isn't public: reached by reflection, and without it the
    // window is sized to the box instead).
    private boolean mBoxTouchArea;
    private int mBoxFill, mBoxEdge;

    // Only the box takes a finger (and the room above it while the menu is
    // up): the rest of the window lets taps through to the chat.
    private void boxTouchArea(View root) {
        try {
            Class<?> listener = Class.forName("android.view.ViewTreeObserver$OnComputeInternalInsetsListener");
            Object proxy = java.lang.reflect.Proxy.newProxyInstance(listener.getClassLoader(),
                    new Class<?>[] { listener }, (self, method, args) -> {
                        switch (method.getName()) {
                            case "onComputeInternalInsets": {
                                if (!mBoxTouchArea) {
                                    return null;
                                }
                                // The window less its top: what's above the box
                                // (or above the menu's room while it's up).
                                try {
                                    Object info = args[0];
                                    android.graphics.Rect inset = (android.graphics.Rect) info.getClass()
                                            .getField("contentInsets").get(info);
                                    EditText box = mBox;
                                    int top = box.getTop() - (mBoxMenuUp ? mBoxFrame.mMenuRoom : 0);
                                    inset.set(0, Math.max(0, top), 0, 0);
                                    info.getClass().getMethod("setTouchableInsets", int.class).invoke(info, 1);
                                } catch (Throwable e) {
                                    android.util.Log.w("Whisker", "message box: no touch area of its own", e);
                                    mBoxTouchArea = false;
                                    root.post(() -> boxLayout());
                                }
                                return null;
                            }
                            case "equals":
                                return self == args[0];
                            case "hashCode":
                                return System.identityHashCode(self);
                            case "toString":
                                return "Whisker message box";
                            default:
                                return null;
                        }
                    });
            android.view.ViewTreeObserver.class.getMethod("addOnComputeInternalInsetsListener", listener)
                    .invoke(root.getViewTreeObserver(), proxy);
            mBoxTouchArea = true;
        } catch (Throwable e) {
            android.util.Log.w("Whisker", "message box: no touch area of its own", e);
            mBoxTouchArea = false;
        }
    }

    // The box itself: its colour, rounded corners and (while typing) edge.
    private void boxCard() {
        android.graphics.drawable.GradientDrawable card = new android.graphics.drawable.GradientDrawable();
        card.setColor(mBoxFill);
        card.setCornerRadius(mBoxPadY * 1.2f);
        if (mBox.hasFocus()) {
            card.setStroke(Math.max(1, Math.round(mBoxPadY / 10f)), mBoxEdge);
        }
        mBox.setBackground(card);
        mBox.setPadding(mBoxPadX, mBoxPadY, mBoxPadX, mBoxPadY);
    }

    private android.view.WindowManager.LayoutParams boxParams(int x, int y, int w, int h) {
        android.view.WindowManager.LayoutParams p = new android.view.WindowManager.LayoutParams(
                android.view.WindowManager.LayoutParams.TYPE_APPLICATION);
        p.token = mActivity.getWindow().getAttributes().token;
        p.format = android.graphics.PixelFormat.TRANSLUCENT;
        p.gravity = Gravity.TOP | Gravity.START;
        // Where the app's own window starts on the screen: Slint's places
        // are from there.
        int[] at = new int[2];
        mActivity.getWindow().getDecorView().getLocationOnScreen(at);
        // The whole box inside its edge, so a finger anywhere in it (its
        // padding too) lands on the text box.
        p.x = at[0] + x - mBoxPadX;
        // One size the whole time (as tall as the box gets, and room for the
        // Cut / Copy / Paste menu above it), only the box itself taking a
        // finger (see boxTouchArea): on phones a window changing size showed
        // its old picture for a frame, and the text jumped as the box grew,
        // shrank, or made room for the menu. Without a touch area of its own
        // the window is only as big as the box.
        p.width = w + 2 * mBoxPadX;
        p.height = mBoxTouchArea
                ? mBoxMost + 2 * mBoxPadY + mBoxFrame.mMenuRoom
                : h + 2 * mBoxPadY + (mBoxMenuUp ? mBoxFrame.mMenuRoom : 0);
        // From the box's bottom (the text sits at the window's bottom). Placed
        // from the screen's bottom instead, the edge it went from had to be
        // learned, and on a phone it was learned wrong: the box sat a row low,
        // over the Send button.
        p.y = at[1] + y + h + mBoxPadY - p.height;
        p.flags = android.view.WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL
                | android.view.WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH
                | android.view.WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN
                | (mBoxFocusable ? 0 : android.view.WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE);
        if (Build.VERSION.SDK_INT >= 28) {
            p.layoutInDisplayCutoutMode = android.view.WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS;
        }
        p.softInputMode = android.view.WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING;
        p.windowAnimations = 0;
        p.alpha = mBoxVeiled ? 0f : 1f;
        p.setTitle("Whisker message box");
        return p;
    }

    // The box's window's place and flags (with no limits, the screen's edges
    // weren't the edges for the Cut / Copy / Paste menu, which ran off the
    // right of the screen).
    private void boxAttributes(android.view.WindowManager.LayoutParams p) {
        android.view.Window win = mBoxDialog.getWindow();
        win.setAttributes(p);
        // Its flags only take when set as flags.
        int mask = android.view.WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL
                | android.view.WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH
                | android.view.WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN
                | android.view.WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS
                | android.view.WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
                | android.view.WindowManager.LayoutParams.FLAG_DIM_BEHIND;
        win.setFlags(p.flags & mask, mask);
    }

    private void boxLayout() {
        if (!mBoxShowing) {
            return;
        }
        boxAttributes(boxParams(mBoxX, mBoxY, mBoxW, mBoxH));
    }
    // Text being set from Rust: not said back.
    private boolean mBoxSetting;
    private int mBoxReported = -1;
    private int mBoxX, mBoxY, mBoxW, mBoxH;
    private int mBoxSlintY;
    private boolean mBoxAnchored;

    private EditText box() {
        if (mBox != null) {
            return mBox;
        }
        EditText box = new EditText(mActivity) {
            // Before Android 12 (no content listener): Paste with a picture
            // or files on the clipboard sends them to Whisker instead.
            @Override
            public boolean onTextContextMenuItem(int id) {
                if (Build.VERSION.SDK_INT < 31 && (id == android.R.id.paste || id == android.R.id.pasteAsPlainText)
                        && boxPasteClipboard()) {
                    return true;
                }
                return super.onTextContextMenuItem(id);
            }
        };
        // Pictures, videos and files pasted or sent by the keyboard (its
        // GIFs and stickers) go to Whisker to send; text pastes as usual.
        if (Build.VERSION.SDK_INT >= 31) {
            box.setOnReceiveContentListener(new String[] { "image/*", "video/*", "audio/*", "application/*" },
                    (v, payload) -> {
                        ClipData clip = payload.getClip();
                        java.util.ArrayList<android.net.Uri> uris = new java.util.ArrayList<>();
                        ClipData rest = null;
                        for (int i = 0; i < clip.getItemCount(); i++) {
                            ClipData.Item item = clip.getItemAt(i);
                            if (item.getUri() != null) {
                                uris.add(item.getUri());
                            } else if (rest == null) {
                                rest = new ClipData(clip.getDescription(), item);
                            } else {
                                rest.addItem(item);
                            }
                        }
                        if (!uris.isEmpty()) boxSendUris(uris);
                        return rest == null ? null : new android.view.ContentInfo.Builder(payload).setClip(rest).build();
                    });
        }
        box.setBackground(null);
        box.setPadding(0, 0, 0, 0);
        box.setGravity(Gravity.TOP | Gravity.START);
        box.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                | InputType.TYPE_TEXT_FLAG_CAP_SENTENCES | InputType.TYPE_TEXT_FLAG_AUTO_CORRECT);
        box.setImeOptions(EditorInfo.IME_FLAG_NO_EXTRACT_UI);
        box.setHorizontallyScrolling(false);
        box.setVerticalScrollBarEnabled(true);
        // No magnifier while dragging a selection: Android only shows it on
        // a text box that isn't rotated, and this turn is too small to see.
        box.setRotation(0.0001f);
        box.addTextChangedListener(new TextWatcher() {
            @Override
            public void beforeTextChanged(CharSequence s, int start, int count, int after) {
            }

            @Override
            public void onTextChanged(CharSequence s, int start, int before, int count) {
            }

            @Override
            public void afterTextChanged(Editable e) {
                if (!mBoxSetting) {
                    boxChanged(e.toString());
                }
                reportBoxHeight();
            }
        });
        box.addOnLayoutChangeListener((v, l, t, r, b, ol, ot, or, ob) -> reportBoxHeight());
        box.setOnFocusChangeListener((v, focused) -> {
            boxCard();
            boxFocused(focused);
        });
        // A finger on it starts typing: its window takes the focus first.
        box.setOnTouchListener((v, ev) -> {
            if (ev.getActionMasked() == MotionEvent.ACTION_DOWN && !mBoxFocusable) {
                boxFocusable(true);
                boxKeyboard();
            }
            return false;
        });
        BoxFrame frame = new BoxFrame(mActivity);
        // Only as tall as its text (up to the most it gets), at the box's
        // bottom: the line being typed stays where it is while the box
        // grows or shrinks around it (the app and this window are drawn
        // apart, a frame or so from each other).
        frame.addView(box, new FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM | Gravity.START));
        // Back while typing: the typing ends (the box stays), and Back goes
        // on to the app.
        frame.mOnBack = () -> {
            boxFocusable(false);
            mBox.clearFocus();
            onBackInvoked();
        };
        mBox = box;
        mBoxFrame = frame;
        frame.mMenuRoom = Math.round(80 * mActivity.getResources().getDisplayMetrics().density);
        frame.mOnMenu = up -> {
            if (mBoxMenuUp == up) {
                return;
            }
            mBoxMenuUp = up;
            if (mBoxTouchArea) {
                frame.requestLayout();
            } else {
                boxLayout();
            }
            if (up) {
                // Placed again once the window has the room.
                frame.postDelayed(frame::menuMoved, 60);
                frame.postDelayed(frame::menuMoved, 200);
            }
        };
        android.app.Dialog dialog = new android.app.Dialog(mActivity, android.R.style.Theme_Translucent_NoTitleBar) {
            // A tap outside the box (on the chat) puts the Cut / Copy / Paste
            // menu away, as it would in one window.
            @Override
            public boolean onTouchEvent(android.view.MotionEvent ev) {
                if (ev.getActionMasked() == android.view.MotionEvent.ACTION_OUTSIDE) {
                    frame.endMenu();
                }
                return super.onTouchEvent(ev);
            }
        };
        dialog.requestWindowFeature(android.view.Window.FEATURE_NO_TITLE);
        dialog.setCancelable(false);
        dialog.setCanceledOnTouchOutside(false);
        dialog.setContentView(frame);
        android.view.Window win = dialog.getWindow();
        win.setBackgroundDrawable(new android.graphics.drawable.ColorDrawable(0));
        win.clearFlags(android.view.WindowManager.LayoutParams.FLAG_DIM_BEHIND);
        View decor = win.getDecorView();
        decor.setPadding(0, 0, 0, 0);
        // The box is placed exactly: no room made for the system's bars.
        decor.setOnApplyWindowInsetsListener((v, insets) -> insets.consumeSystemWindowInsets());
        // Each time the window's shown (a new one each time), its touch area.
        decor.addOnAttachStateChangeListener(new View.OnAttachStateChangeListener() {
            @Override
            public void onViewAttachedToWindow(View v) {
                boolean had = mBoxTouchArea;
                boxTouchArea(v);
                if (had != mBoxTouchArea) {
                    v.post(() -> boxLayout());
                }
            }

            @Override
            public void onViewDetachedFromWindow(View v) {
            }
        });
        mBoxDialog = dialog;
        return box;
    }

    // Focus in the box and the keyboard up, once its window has the focus
    // (asked before that, the keyboard doesn't come).
    private void boxKeyboard() {
        EditText box = mBox;
        InputMethodManager imm = mActivity.getSystemService(InputMethodManager.class);
        Runnable show = () -> {
            box.requestFocus();
            imm.showSoftInput(box, 0);
        };
        if (box.hasWindowFocus()) {
            box.post(show);
            return;
        }
        box.getViewTreeObserver().addOnWindowFocusChangeListener(
                new android.view.ViewTreeObserver.OnWindowFocusChangeListener() {
                    @Override
                    public void onWindowFocusChanged(boolean hasFocus) {
                        if (hasFocus) {
                            box.getViewTreeObserver().removeOnWindowFocusChangeListener(this);
                            box.post(show);
                        }
                    }
                });
    }

    private void boxFocusable(boolean on) {
        if (mBoxFocusable == on) {
            return;
        }
        mBoxFocusable = on;
        boxLayout();
    }

    private void reportBoxHeight() {
        if (mBox == null) {
            return;
        }
        mBox.post(() -> {
            if (mBox.getLayout() == null) {
                return;
            }
            // As tall as it wants to be (with the hint when empty), less
            // its padding (the box's own).
            int h = mBox.getMeasuredHeight() - mBox.getPaddingTop() - mBox.getPaddingBottom();
            if (h <= 0) {
                return;
            }
            if (h != mBoxReported) {
                mBoxReported = h;
                boxHeight(h);
            }
        });
    }

    // Where the box goes, in the window's pixels; put away when not shown.
    public void box_place(boolean shown, int x, int y, int w, int h, int most, int padX, int padY) {
        mActivity.runOnUiThread(() -> {
            EditText box = box();
            if (!shown) {
                mBoxPending = false;
                if (mBoxShowing) {
                    if (box.hasFocus()) {
                        mActivity.getSystemService(InputMethodManager.class)
                                .hideSoftInputFromWindow(box.getWindowToken(), 0);
                        box.clearFocus();
                    }
                    mBoxFocusable = false;
                    mBoxAnchored = false;
                    mBoxMenuUp = false;
                    mBoxDialog.dismiss();
                    mBoxShowing = false;
                }
                return;
            }
            mBoxWant = new int[] { x, y, w, h, most, padX, padY };
            // Slint says where the top and the height are one at a time: both
            // go to the box's window together, once a frame.
            if (!mBoxPending) {
                mBoxPending = true;
                android.view.Choreographer.getInstance().postFrameCallback(t -> boxApply());
            }
        });
    }

    private boolean mBoxPending;
    private int[] mBoxWant;
    private int mBoxPadX, mBoxPadY, mBoxMost;

    private void boxApply() {
        if (!mBoxPending) {
            return;
        }
        mBoxPending = false;
        EditText box = box();
        int x = mBoxWant[0], y = mBoxWant[1], w = mBoxWant[2], h = mBoxWant[3];
        int most = mBoxWant[4], padX = mBoxWant[5], padY = mBoxWant[6];
        if (padX != mBoxPadX || padY != mBoxPadY || most != mBoxMost) {
            mBoxPadX = padX;
            mBoxPadY = padY;
            mBoxMost = most;
            box.setMinHeight(4 * padY);
            box.setMaxHeight(most + 2 * padY);
            boxCard();
            boxLayout();
        }
        if (mBoxShowing && x == mBoxX && y == mBoxSlintY && w == mBoxW && h == mBoxH) {
            return;
        }
        // Only the height changed (the top still to come): the box keeps
        // its bottom, where the text sits, until the top comes.
        boolean grewOnly = mBoxShowing && !mBoxAnchored && h != mBoxH && y == mBoxSlintY
                && x == mBoxX && w == mBoxW;
        int bottom = mBoxY + mBoxH;
        mLastBoxMove = SystemClock.uptimeMillis();
        mBoxSlintY = y;
        mBoxX = x;
        mBoxW = w;
        mBoxH = h;
        mBoxY = grewOnly ? bottom - h : y;
        mBoxAnchored = grewOnly;
        if (grewOnly) {
            // The top normally comes within a frame or two; if it never
            // does, the box goes where it was told.
            final int want = y;
            mBoxFrame.postDelayed(() -> {
                if (mBoxAnchored && mBoxShowing && mBoxSlintY == want) {
                    mBoxAnchored = false;
                    mBoxY = want;
                    boxLayout();
                }
            }, 150);
        }
        if (mBoxShowing) {
            boxLayout();
        } else if (mActivity.getWindow().getAttributes().token != null) {
            boxAttributes(boxParams(x, y, w, h));
            mBoxDialog.show();
            mBoxShowing = true;
        }
    }

    public void box_style(int textColor, int hintColor, int highlightColor, int fillColor, int edgeColor,
            float textPx, String hint) {
        mActivity.runOnUiThread(() -> {
            EditText box = box();
            mBoxFill = fillColor;
            mBoxEdge = edgeColor;
            boxCard();
            box.setTextColor(textColor);
            box.setHintTextColor(hintColor);
            box.setHighlightColor(highlightColor);
            box.setTextSize(TypedValue.COMPLEX_UNIT_PX, textPx);
            box.setHint(hint);
        });
    }

    // Sets the text, unless it's what's there (what was typed, said back).
    // `cursor` is in UTF-16 units; below 0 leaves it where it is.
    public void box_set_text(String text, int cursor) {
        mActivity.runOnUiThread(() -> {
            EditText box = box();
            if (!box.getText().toString().equals(text)) {
                mBoxSetting = true;
                box.setText(text);
                mBoxSetting = false;
                if (cursor < 0) {
                    box.setSelection(text.length());
                }
            }
            if (cursor >= 0) {
                box.setSelection(Math.min(cursor, box.getText().length()));
            }
        });
    }

    public void box_focus(boolean focus) {
        mActivity.runOnUiThread(() -> {
            EditText box = box();
            InputMethodManager imm = mActivity.getSystemService(InputMethodManager.class);
            if (focus) {
                if (!mBoxShowing) {
                    return;
                }
                boxFocusable(true);
                boxKeyboard();
            } else if (mBoxFocusable) {
                imm.hideSoftInputFromWindow(box.getWindowToken(), 0);
                box.clearFocus();
                boxFocusable(false);
            }
        });
    }

    public static native void boxChanged(String text);

    /** Files pasted into the box: "descriptor<TAB>name" lines, the descriptors Whisker's to own. */
    public static native void boxFiles(String list);

    /** The clipboard's pictures or files (not text) sent to Whisker; false if it has none. */
    private boolean boxPasteClipboard() {
        ClipboardManager cm = (ClipboardManager) mActivity.getSystemService(Context.CLIPBOARD_SERVICE);
        ClipData clip = cm == null ? null : cm.getPrimaryClip();
        if (clip == null) return false;
        java.util.ArrayList<android.net.Uri> uris = new java.util.ArrayList<>();
        for (int i = 0; i < clip.getItemCount(); i++) {
            android.net.Uri u = clip.getItemAt(i).getUri();
            if (u == null) continue;
            String type = mActivity.getContentResolver().getType(u);
            if (type != null && !type.startsWith("text/")) uris.add(u);
        }
        if (uris.isEmpty()) return false;
        boxSendUris(uris);
        return true;
    }

    /** Opens each now (while Whisker may read it) and hands the descriptors over. */
    private void boxSendUris(java.util.List<android.net.Uri> uris) {
        StringBuilder list = new StringBuilder();
        for (android.net.Uri u : uris) {
            try {
                android.os.ParcelFileDescriptor pfd = mActivity.getContentResolver().openFileDescriptor(u, "r");
                if (pfd == null) continue;
                String name = displayName(mActivity, u);
                if (name == null || name.trim().isEmpty()) {
                    String type = mActivity.getContentResolver().getType(u);
                    String ext = type == null ? null : android.webkit.MimeTypeMap.getSingleton().getExtensionFromMimeType(type);
                    name = "pasted" + (ext == null ? "" : "." + ext);
                }
                list.append(pfd.detachFd()).append('\t').append(name.replace('\t', ' ').replace('\n', ' ')).append('\n');
            } catch (Exception e) {
                Log.w("Whisker", "couldn't open a pasted file", e);
            }
        }
        if (list.length() > 0) boxFiles(list.toString());
    }

    public static native void boxHeight(int px);

    public static native void boxFocused(boolean focused);

    public static native void updateText(String text, int cursorPosition, int anchorPosition, int preeditStart,
            int preeditEnd);

    public static native void updateSelection(int cursorPosition, int anchorPosition);

    public static native void setNightMode(int nightMode);

    public static native void setFontScale(float fontScale);

    public static native void onBackInvoked();

    public static native void moveCursorHandle(int id, int posX, int posY);

    public static native void popupMenuAction(int id);

    public static native void setInsets(int windowTop, int windowLeft, int windowBottom, int windowRight,
            int safeAreaTop, int safeAreaLeft, int safeAreaBottom, int safeAreaRight,
            int keyboardTop, int keyboardLeft, int keyboardBottom, int keyboardRight);

    public void set_imm_data(String text, int cursorPosition, int anchorPosition, int preeditStart, int preeditEnd,
            int curX, int curY, int anchorX, int anchorY, int cursorHeight, int inputType,
            boolean showCursorHandles) {
        mActivity.runOnUiThread(() -> {
            int selStart = Math.min(cursorPosition, anchorPosition);
            int selEnd = Math.max(cursorPosition, anchorPosition);
            mInputView.setText(text, selStart, selEnd, preeditStart, preeditEnd, inputType);
            int numHandles = 0;
            if (showCursorHandles) {
                numHandles = cursorPosition == anchorPosition ? 1 : 2;
            }
            if (cursorPosition < anchorPosition) {
                mInputView.setCursorPos(curX, curY, anchorX, anchorY, cursorHeight, numHandles);
            } else {
                mInputView.setCursorPos(anchorX, anchorY, curX, curY, cursorHeight, numHandles);
            }
        });
    }

    // Moves the cursor handles only (the text scrolled under them): the text
    // and selection the keyboard has are left alone. See set_imm_data.
    public void set_handles(int cursorPosition, int anchorPosition, int curX, int curY, int anchorX, int anchorY,
            int cursorHeight, boolean showCursorHandles) {
        mActivity.runOnUiThread(() -> {
            int numHandles = 0;
            if (showCursorHandles) {
                numHandles = cursorPosition == anchorPosition ? 1 : 2;
            }
            if (cursorPosition < anchorPosition) {
                mInputView.setCursorPos(curX, curY, anchorX, anchorY, cursorHeight, numHandles);
            } else {
                mInputView.setCursorPos(anchorX, anchorY, curX, curY, cursorHeight, numHandles);
            }
        });
    }

    public void set_handle_color(int color) {
        mActivity.runOnUiThread(() -> mInputView.setHandleColor(color));
    }

    // Uses dark system bar icons when `light` is true, light ones otherwise.
    public void set_light_system_bars(boolean light) {
        mActivity.runOnUiThread(() -> {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                int mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                        | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                mActivity.getWindow().getInsetsController().setSystemBarsAppearance(light ? mask : 0, mask);
                return;
            }
            int flags = View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR;
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                flags |= View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
            }
            View decorView = mActivity.getWindow().getDecorView();
            int visibility = decorView.getSystemUiVisibility();
            decorView.setSystemUiVisibility(light ? visibility | flags : visibility & ~flags);
        });
    }

    public int color_scheme() {
        return mActivity.getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
    }

    public float font_scale() {
        return mActivity.getResources().getConfiguration().fontScale;
    }

    public boolean animators_enabled() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            return ValueAnimator.areAnimatorsEnabled();
        }
        return Settings.Global.getFloat(mActivity.getContentResolver(), Settings.Global.ANIMATOR_DURATION_SCALE, 1.0f) != 0;
    }

    public int accent_color() {
        TypedArray a = mActivity.getTheme().obtainStyledAttributes(new int[] { android.R.attr.colorAccent });
        int color = a.getColor(0, 0);
        a.recycle();
        return color;
    }

    // Get the size of the window
    public Rect get_view_rect() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            // On Android 11 and above, we can get the window bounds directly
            return mActivity.getWindowManager().getCurrentWindowMetrics().getBounds();
        }
        View rootView = rootView();
        return new Rect(rootView.getLeft(), rootView.getTop(), rootView.getRight(), rootView.getBottom());
    }

    // On SDK level < 30, returns the inset for the safe area and the keyboard.
    // On SDK level >= 30, returns the inset for the safe area only.
    public Rect get_safe_area() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            return safeArea(mActivity.getWindowManager().getCurrentWindowMetrics().getWindowInsets());
        }
        // Note: `View.getRootWindowInsets` requires API level 23 or above
        WindowInsets insets = rootView().getRootWindowInsets();
        if (insets == null) {
            return new Rect();
        }
        return new Rect(
                insets.getStableInsetLeft(),
                insets.getStableInsetTop(),
                insets.getStableInsetRight(),
                insets.getStableInsetBottom());
    }

    public void show_action_menu() {
        mActivity.runOnUiThread(mInputView::showActionMenu);
    }

    public void defer_action_menu(boolean deferred) {
        mActivity.runOnUiThread(() -> mInputView.deferActionMenu(deferred));
    }

    public void hide_action_menu() {
        mActivity.runOnUiThread(mInputView::finishActionMenu);
    }

    public void set_dragging(boolean dragging) {
        mActivity.runOnUiThread(() -> mInputView.setDragging(dragging));
    }

    public String get_clipboard() {
        FutureTask<String> future = new FutureTask<>(() -> {
            ClipData clip = mActivity.getSystemService(ClipboardManager.class).getPrimaryClip();
            if (clip == null || clip.getItemCount() == 0) {
                return null;
            }
            CharSequence text = clip.getItemAt(0).coerceToText(mActivity);
            return text == null ? null : text.toString();
        });

        mActivity.runOnUiThread(future);
        try {
            return future.get();
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return null;
        } catch (ExecutionException e) {
            Log.w("slint", "Failed to read the clipboard", e.getCause());
            return null;
        }
    }

    public void set_clipboard(String text) {
        mActivity.runOnUiThread(() -> mActivity.getSystemService(ClipboardManager.class)
                .setPrimaryClip(ClipData.newPlainText(null, text)));
    }

    // ---- Whisker: files between apps, never through the phone's storage ----

    /**
     * Asks another app for files (Files, a gallery, Enclave…): Android's list of the apps
     * that can give one, then that app. Opens over Whisker and is gone again at once; what
     * was picked waits in {@link #awaitPicked} as open descriptors, read in memory by Whisker.
     */
    public static class Pick extends Activity {
        static final java.util.concurrent.LinkedBlockingQueue<Object[]> sPicked = new java.util.concurrent.LinkedBlockingQueue<>();
        private boolean mDelivered;

        @Override
        protected void onCreate(android.os.Bundle saved) {
            super.onCreate(saved);
            // Back from being recreated: the request is still out.
            if (saved != null && saved.getBoolean("asked")) return;
            android.content.Intent get = new android.content.Intent(android.content.Intent.ACTION_GET_CONTENT);
            get.setType("*/*");
            get.addCategory(android.content.Intent.CATEGORY_OPENABLE);
            get.putExtra(android.content.Intent.EXTRA_ALLOW_MULTIPLE, getIntent().getBooleanExtra("multi", false));
            String[] mimes = getIntent().getStringArrayExtra("mimes");
            if (mimes != null && mimes.length > 0) get.putExtra(android.content.Intent.EXTRA_MIME_TYPES, mimes);
            // The app the user picked from Whisker's own list ("package/activity"): opened
            // directly. Android's chooser would open its Files app when that's the only one,
            // and in a Secure Folder that shows nothing but Recent.
            String target = getIntent().getStringExtra("target");
            try {
                if (target != null) {
                    int slash = target.indexOf('/');
                    get.setClassName(target.substring(0, slash), target.substring(slash + 1));
                    startActivityForResult(get, 1);
                } else {
                    startActivityForResult(android.content.Intent.createChooser(get, getIntent().getStringExtra("title")), 1);
                }
            } catch (Exception e) {
                Log.w("Whisker", "no app to pick files from", e);
                deliver(new int[0], new String[0]);
            }
        }

        @Override
        protected void onSaveInstanceState(android.os.Bundle out) {
            super.onSaveInstanceState(out);
            out.putBoolean("asked", true);
        }

        @Override
        protected void onActivityResult(int request, int result, android.content.Intent data) {
            java.util.ArrayList<android.net.Uri> uris = new java.util.ArrayList<>();
            if (result == RESULT_OK && data != null) {
                ClipData clip = data.getClipData();
                if (clip != null) {
                    for (int i = 0; i < clip.getItemCount(); i++) {
                        if (clip.getItemAt(i).getUri() != null) uris.add(clip.getItemAt(i).getUri());
                    }
                }
                if (uris.isEmpty() && data.getData() != null) uris.add(data.getData());
            }
            // Opened here, while this activity holds the right to read them; the descriptors
            // keep working after it's gone.
            int[] fds = new int[uris.size()];
            String[] names = new String[uris.size()];
            int n = 0;
            for (android.net.Uri u : uris) {
                try {
                    android.os.ParcelFileDescriptor pfd = getContentResolver().openFileDescriptor(u, "r");
                    if (pfd == null) continue;
                    names[n] = displayName(this, u);
                    fds[n++] = pfd.detachFd();
                } catch (Exception e) {
                    Log.w("Whisker", "couldn't open a picked file", e);
                }
            }
            deliver(java.util.Arrays.copyOf(fds, n), java.util.Arrays.copyOf(names, n));
        }

        private void deliver(int[] fds, String[] names) {
            if (!mDelivered) {
                mDelivered = true;
                sPicked.offer(new Object[] { fds, names });
            }
            finish();
            overridePendingTransition(0, 0);
        }

        @Override
        protected void onDestroy() {
            super.onDestroy();
            // Gone without an answer (not just recreated): nothing was picked.
            if (!mDelivered && !isChangingConfigurations()) {
                mDelivered = true;
                sPicked.offer(new Object[] { new int[0], new String[0] });
            }
        }
    }

    /**
     * Asks where to save: Android's own "save to" screen for one file (a name given), or for
     * a folder to save several in (no name). Opens over Whisker and is gone again at once; the
     * place picked (a content:// address, or null when cancelled) waits in {@link #awaitSaveAs}.
     */
    public static class SaveAs extends Activity {
        static final java.util.concurrent.LinkedBlockingQueue<Object[]> sPlace = new java.util.concurrent.LinkedBlockingQueue<>();
        private boolean mDelivered;

        @Override
        protected void onCreate(android.os.Bundle saved) {
            super.onCreate(saved);
            if (saved != null && saved.getBoolean("asked")) return;
            String name = getIntent().getStringExtra("name");
            android.content.Intent i;
            if (name == null) {
                i = new android.content.Intent(android.content.Intent.ACTION_OPEN_DOCUMENT_TREE);
            } else {
                i = new android.content.Intent(android.content.Intent.ACTION_CREATE_DOCUMENT);
                i.addCategory(android.content.Intent.CATEGORY_OPENABLE);
                String mime = getIntent().getStringExtra("mime");
                i.setType(mime == null || mime.isEmpty() ? "application/octet-stream" : mime);
                i.putExtra(android.content.Intent.EXTRA_TITLE, name);
            }
            try {
                startActivityForResult(i, 2);
            } catch (Exception e) {
                Log.w("Whisker", "no app to save files with", e);
                deliver(null);
            }
        }

        @Override
        protected void onSaveInstanceState(android.os.Bundle out) {
            super.onSaveInstanceState(out);
            out.putBoolean("asked", true);
        }

        @Override
        protected void onActivityResult(int request, int result, android.content.Intent data) {
            android.net.Uri u = result == RESULT_OK && data != null ? data.getData() : null;
            if (u != null && getIntent().getStringExtra("name") == null) {
                // Kept while Whisker writes the files there (they come after downloading);
                // let go again by releasePlace.
                try {
                    getContentResolver().takePersistableUriPermission(u,
                            android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION | android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
                } catch (Exception e) {
                    Log.w("Whisker", "couldn't keep the right to write to the folder", e);
                }
            }
            deliver(u == null ? null : u.toString());
        }

        private void deliver(String place) {
            if (!mDelivered) {
                mDelivered = true;
                sPlace.offer(new Object[] { place });
            }
            finish();
            overridePendingTransition(0, 0);
        }

        @Override
        protected void onDestroy() {
            super.onDestroy();
            if (!mDelivered && !isChangingConfigurations()) {
                mDelivered = true;
                sPlace.offer(new Object[] { null });
            }
        }
    }

    /** Opens Android's "save to" screen (see {@link SaveAs}); name null asks for a folder. */
    public static void saveAs(Activity a, String name, String mime) {
        SaveAs.sPlace.clear();
        android.content.Intent i = new android.content.Intent(a, SaveAs.class);
        if (name != null) i.putExtra("name", name);
        i.putExtra("mime", mime);
        a.runOnUiThread(() -> {
            try {
                a.startActivity(i);
            } catch (Exception e) {
                Log.w("Whisker", "couldn't open the save screen", e);
                SaveAs.sPlace.offer(new Object[] { null });
            }
        });
    }

    /** Waits for {@link SaveAs}'s answer: the place's address, or null. */
    public static String awaitSaveAs() throws InterruptedException {
        return (String) SaveAs.sPlace.take()[0];
    }

    /** A descriptor to write the file at `uri` with (emptied first), or -1. */
    public static int openToWrite(Activity a, String uri) {
        try {
            android.os.ParcelFileDescriptor pfd = a.getContentResolver().openFileDescriptor(android.net.Uri.parse(uri), "wt");
            return pfd == null ? -1 : pfd.detachFd();
        } catch (Exception e) {
            Log.w("Whisker", "couldn't open the saved file", e);
            return -1;
        }
    }

    /** A new file named `name` in the folder `tree` (from {@link SaveAs}): its address, or null. */
    public static String createIn(Activity a, String tree, String name, String mime) {
        try {
            android.net.Uri t = android.net.Uri.parse(tree);
            android.net.Uri dir = android.provider.DocumentsContract.buildDocumentUriUsingTree(t, android.provider.DocumentsContract.getTreeDocumentId(t));
            android.net.Uri made = android.provider.DocumentsContract.createDocument(a.getContentResolver(), dir, mime, name);
            return made == null ? null : made.toString();
        } catch (Exception e) {
            Log.w("Whisker", "couldn't make a file in the folder", e);
            return null;
        }
    }

    /** The name people know a picked place (file or folder) by. */
    public static String placeName(Activity a, String uri) {
        android.net.Uri u = android.net.Uri.parse(uri);
        try {
            if (android.provider.DocumentsContract.isTreeUri(u)) {
                u = android.provider.DocumentsContract.buildDocumentUriUsingTree(u, android.provider.DocumentsContract.getTreeDocumentId(u));
            }
        } catch (Exception e) {
            // As it is.
        }
        return displayName(a, u);
    }

    /** Removes a file made for a save that failed. */
    public static void deleteDocument(Activity a, String uri) {
        try {
            android.provider.DocumentsContract.deleteDocument(a.getContentResolver(), android.net.Uri.parse(uri));
        } catch (Exception e) {
            // Already gone, or can't be: left.
        }
    }

    /** Lets go of the right to write to a folder picked with {@link SaveAs}. */
    public static void releasePlace(Activity a, String uri) {
        try {
            a.getContentResolver().releasePersistableUriPermission(android.net.Uri.parse(uri),
                    android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION | android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
        } catch (Exception e) {
            // Not held.
        }
    }

    static String displayName(Context c, android.net.Uri u) {
        try (android.database.Cursor cur = c.getContentResolver().query(u,
                new String[] { android.provider.OpenableColumns.DISPLAY_NAME }, null, null, null)) {
            if (cur != null && cur.moveToFirst() && !cur.isNull(0)) {
                String s = cur.getString(0);
                if (s != null && !s.isEmpty()) return s;
            }
        } catch (Exception e) {
            // No name given: the address's end is used.
        }
        String s = u.getLastPathSegment();
        return s == null || s.isEmpty() ? "file" : s;
    }

    /** Opens the list of apps to pick files from (see {@link Pick}). */
    public static void pickFromApps(Activity a, String title, boolean multi, String[] mimes, String target) {
        Pick.sPicked.clear();
        android.content.Intent i = new android.content.Intent(a, Pick.class);
        i.putExtra("title", title);
        i.putExtra("target", target);
        i.putExtra("multi", multi);
        i.putExtra("mimes", mimes);
        a.runOnUiThread(() -> {
            try {
                a.startActivity(i);
            } catch (Exception e) {
                Log.w("Whisker", "couldn't open the picker", e);
                Pick.sPicked.offer(new Object[] { new int[0], new String[0] });
            }
        });
    }

    /** Waits for {@link Pick}'s answer: { int[] descriptors, String[] names }. */
    public static Object[] awaitPicked() throws InterruptedException {
        return Pick.sPicked.take();
    }

    /**
     * Files Whisker hands to another app, read from Whisker's memory as the app reads them:
     * nothing is written to the phone's storage. A link ends when Whisker says so (it locks,
     * or after a while), and Whisker frees the memory only after that.
     */
    public static class Files extends android.content.ContentProvider {
        static final class Item {
            final String name, mime;
            final java.nio.ByteBuffer data;
            boolean ended;

            Item(String name, String mime, java.nio.ByteBuffer data) {
                this.name = name;
                this.mime = mime;
                this.data = data;
            }
        }

        static final java.util.concurrent.ConcurrentHashMap<String, Item> sItems = new java.util.concurrent.ConcurrentHashMap<>();
        private static android.os.HandlerThread sThread;

        private static synchronized android.os.Handler handler() {
            if (sThread == null) {
                sThread = new android.os.HandlerThread("whisker-files");
                sThread.start();
            }
            return new android.os.Handler(sThread.getLooper());
        }

        /** Makes a link to {@code data} (memory Whisker keeps until {@link #end}). */
        public static String add(Context c, String token, String name, String mime, java.nio.ByteBuffer data) {
            sItems.put(token, new Item(name, mime, data));
            return "content://" + c.getPackageName() + ".files/" + token + "/" + android.net.Uri.encode(name);
        }

        /** Ends a link. Once it returns, nothing reads its memory any more. */
        public static void end(String token) {
            Item it = sItems.remove(token);
            if (it != null) {
                synchronized (it) {
                    it.ended = true;
                }
            }
        }

        private static Item item(android.net.Uri u) {
            List<String> seg = u.getPathSegments();
            return seg.isEmpty() ? null : sItems.get(seg.get(0));
        }

        @Override
        public boolean onCreate() {
            return true;
        }

        @Override
        public String getType(android.net.Uri u) {
            Item it = item(u);
            return it == null ? null : it.mime;
        }

        @Override
        public android.database.Cursor query(android.net.Uri u, String[] projection, String s, String[] a, String o) {
            Item it = item(u);
            if (it == null) return null;
            String[] cols = projection != null ? projection
                    : new String[] { android.provider.OpenableColumns.DISPLAY_NAME, android.provider.OpenableColumns.SIZE };
            android.database.MatrixCursor c = new android.database.MatrixCursor(cols, 1);
            Object[] row = new Object[cols.length];
            for (int i = 0; i < cols.length; i++) {
                if (android.provider.OpenableColumns.DISPLAY_NAME.equals(cols[i])) row[i] = it.name;
                else if (android.provider.OpenableColumns.SIZE.equals(cols[i])) row[i] = (long) it.data.capacity();
            }
            c.addRow(row);
            return c;
        }

        @Override
        public android.os.ParcelFileDescriptor openFile(android.net.Uri u, String mode) throws java.io.FileNotFoundException {
            if (!"r".equals(mode)) throw new SecurityException("read only");
            Item it = item(u);
            if (it == null) throw new java.io.FileNotFoundException("ended");
            android.os.storage.StorageManager sm = getContext().getSystemService(android.os.storage.StorageManager.class);
            try {
                return sm.openProxyFileDescriptor(android.os.ParcelFileDescriptor.MODE_READ_ONLY,
                        new android.os.ProxyFileDescriptorCallback() {
                            @Override
                            public long onGetSize() {
                                return it.data.capacity();
                            }

                            @Override
                            public int onRead(long offset, int size, byte[] out) throws android.system.ErrnoException {
                                synchronized (it) {
                                    if (it.ended) throw new android.system.ErrnoException("read", android.system.OsConstants.EACCES);
                                    long left = it.data.capacity() - offset;
                                    if (left <= 0) return 0;
                                    int n = (int) Math.min(size, left);
                                    java.nio.ByteBuffer d = it.data.duplicate();
                                    d.position((int) offset);
                                    d.get(out, 0, n);
                                    return n;
                                }
                            }

                            @Override
                            public void onRelease() {
                            }
                        }, handler());
            } catch (java.io.IOException e) {
                throw new java.io.FileNotFoundException(e.toString());
            }
        }

        @Override
        public android.net.Uri insert(android.net.Uri u, android.content.ContentValues v) {
            return null;
        }

        @Override
        public int delete(android.net.Uri u, String s, String[] a) {
            return 0;
        }

        @Override
        public int update(android.net.Uri u, android.content.ContentValues v, String s, String[] a) {
            return 0;
        }
    }

    private static android.content.Intent targetsIntent(Activity a, boolean view, String mime) {
        android.content.Intent i = new android.content.Intent(
                view ? android.content.Intent.ACTION_VIEW : android.content.Intent.ACTION_SEND);
        if (view) i.setDataAndType(android.net.Uri.parse("content://" + a.getPackageName() + ".files/x"), mime);
        else i.setType(mime);
        return i;
    }

    /**
     * The apps (never people or chats) that can take a file of this type: "package/activity"
     * then its name, a line each. {@code view}: those that open it, else those it can be sent to.
     */
    public static String[] fileTargets(Activity a, boolean view, String mime) {
        android.content.pm.PackageManager pm = a.getPackageManager();
        List<android.content.pm.ResolveInfo> found = pm.queryIntentActivities(targetsIntent(a, view, mime), 0);
        java.util.ArrayList<String> out = new java.util.ArrayList<>();
        for (android.content.pm.ResolveInfo r : found) {
            android.content.pm.ActivityInfo ai = r.activityInfo;
            if (ai == null || ai.packageName.equals(a.getPackageName())) continue;
            out.add(ai.packageName + "/" + ai.name + "\n" + r.loadLabel(pm));
        }
        return out.toArray(new String[0]);
    }

    /** The apps files can be picked from (Enclave, a gallery, Files…): "package/activity" then its name. */
    public static String[] pickSources(Activity a) {
        android.content.Intent get = new android.content.Intent(android.content.Intent.ACTION_GET_CONTENT);
        get.setType("*/*");
        get.addCategory(android.content.Intent.CATEGORY_OPENABLE);
        android.content.pm.PackageManager pm = a.getPackageManager();
        java.util.ArrayList<String> out = new java.util.ArrayList<>();
        for (android.content.pm.ResolveInfo r : pm.queryIntentActivities(get, 0)) {
            android.content.pm.ActivityInfo ai = r.activityInfo;
            if (ai == null || ai.packageName.equals(a.getPackageName())) continue;
            out.add(ai.packageName + "/" + ai.name + "\n" + r.loadLabel(pm));
        }
        return out.toArray(new String[0]);
    }

    /** Every app that can be sent files, for Settings: "package" then its name. */
    public static String[] shareApps(Activity a) {
        android.content.pm.PackageManager pm = a.getPackageManager();
        java.util.LinkedHashMap<String, String> apps = new java.util.LinkedHashMap<>();
        for (boolean view : new boolean[] { false, true }) {
            for (android.content.pm.ResolveInfo r : pm.queryIntentActivities(targetsIntent(a, view, "*/*"), 0)) {
                android.content.pm.ActivityInfo ai = r.activityInfo;
                if (ai == null || ai.packageName.equals(a.getPackageName()) || apps.containsKey(ai.packageName)) continue;
                CharSequence label = ai.applicationInfo != null ? ai.applicationInfo.loadLabel(pm) : r.loadLabel(pm);
                apps.put(ai.packageName, label.toString());
            }
        }
        java.util.ArrayList<String> out = new java.util.ArrayList<>();
        for (java.util.Map.Entry<String, String> e : apps.entrySet()) out.add(e.getKey() + "\n" + e.getValue());
        return out.toArray(new String[0]);
    }

    /** An app's icon ("package" or "package/activity"), {@code px} square, as ARGB pixels. */
    public static int[] appIcon(Activity a, String target, int px) {
        try {
            android.content.pm.PackageManager pm = a.getPackageManager();
            int slash = target.indexOf('/');
            Drawable d = slash < 0 ? pm.getApplicationIcon(target)
                    : pm.getActivityIcon(new android.content.ComponentName(target.substring(0, slash), target.substring(slash + 1)));
            android.graphics.Bitmap b = android.graphics.Bitmap.createBitmap(px, px, android.graphics.Bitmap.Config.ARGB_8888);
            android.graphics.Canvas c = new android.graphics.Canvas(b);
            d.setBounds(0, 0, px, px);
            d.draw(c);
            int[] out = new int[px * px];
            b.getPixels(out, 0, px, 0, 0, px, px);
            b.recycle();
            return out;
        } catch (Exception e) {
            return null;
        }
    }

    /** Hands several links from {@link Files} to one app at once, as a share. */
    public static boolean sendManyTo(Activity a, String target, String[] uris, String mime) {
        try {
            int slash = target.indexOf('/');
            java.util.ArrayList<android.net.Uri> list = new java.util.ArrayList<>();
            ClipData clip = null;
            for (String s : uris) {
                android.net.Uri u = android.net.Uri.parse(s);
                list.add(u);
                if (clip == null) clip = new ClipData("files", new String[] { mime }, new ClipData.Item(u));
                else clip.addItem(new ClipData.Item(u));
            }
            android.content.Intent i = new android.content.Intent(android.content.Intent.ACTION_SEND_MULTIPLE);
            i.setType(mime);
            i.putParcelableArrayListExtra(android.content.Intent.EXTRA_STREAM, list);
            if (clip != null) i.setClipData(clip);
            i.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION);
            i.setClassName(target.substring(0, slash), target.substring(slash + 1));
            a.startActivity(i);
            return true;
        } catch (Exception e) {
            Log.w("Whisker", "couldn't hand the files over", e);
            return false;
        }
    }

    /** Hands a link from {@link Files} to one app: to open ({@code view}) or as a share. */
    public static boolean sendTo(Activity a, String target, boolean view, String uri, String mime, String name) {
        try {
            int slash = target.indexOf('/');
            android.net.Uri u = android.net.Uri.parse(uri);
            android.content.Intent i = new android.content.Intent(
                    view ? android.content.Intent.ACTION_VIEW : android.content.Intent.ACTION_SEND);
            if (view) {
                i.setDataAndType(u, mime);
            } else {
                i.setType(mime);
                i.putExtra(android.content.Intent.EXTRA_STREAM, u);
            }
            i.setClipData(new ClipData(name, new String[] { mime }, new ClipData.Item(u)));
            i.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION);
            i.setClassName(target.substring(0, slash), target.substring(slash + 1));
            a.startActivity(i);
            return true;
        } catch (Exception e) {
            Log.w("Whisker", "couldn't hand the file over", e);
            return false;
        }
    }
}
