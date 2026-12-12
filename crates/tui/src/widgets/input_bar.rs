//! Input bar shown above the status line.
//!
//! The bar is always a draft, never a field and never absent: it holds what the
//! reader last typed, or a hint when there is nothing. That is the whole of why
//! the bar grew — a draft can be several rows tall, it has a caret that moves,
//! and a dimmed line of text is indistinguishable from output unless it is
//! marked as what it is.
//!
//! Four states, and they are four because the bar is answering two questions at
//! once: what a key would do, and whether there is a draft. The key hints go in
//! the status line beside it, which is a row and has room for seventy columns;
//! the bar itself is for the words.
//!
//! One thing on it is not the words, and only while it is being typed in: a
//! space is a cell that paints nothing, and a caret on a blank cell is a bar on
//! a blank cell, so a key that typed one looked like a key that did nothing.
//! The bar stands a dim `·` in for every space in a draft the reader is
//! composing — Vim's `list`, extended past the trailing whitespace it would
//! mark, because a space typed between two words is as invisible as one typed at
//! the end. The conversation does not do this: a message is read as prose, and
//! a sentence with its spaces dotted is not a sentence any more.
//!
//! A draft reads in the direction it was written in, and under
//! [`BidiMode::Visual`] it is **drawn** in it too: the body row goes through the
//! same [`crate::bidi`] + [`text_row`] pair the conversation panel uses, so a
//! right-to-left draft arrives at the terminal already permuted and its caret
//! and selection land on the cells they belong to. The `: ` and `/` prefix is
//! chrome and stays unpermuted, exactly as a sender tag and a clock are — see
//! [`body_row`].

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::app::{AccountState, App, Focus, Mode, PromptKind, SignIn};
use crate::bidi::{self, BidiMode};
use crate::line;
use crate::text_row;
use crate::wrap::columns;

/// How many content rows the bar may take before it starts scrolling.
///
/// A draft is the reader's own words and the bar is the only place they can be
/// read back, so it is worth taking rows from the conversation for — up to a
/// point. Six is that point: past it the conversation is what the reader is
/// reading, and a bar that took a quarter of a 24-row screen would be answering
/// a question nobody asked.
pub const INPUT_MAX_ROWS: usize = 6;

/// The hint while the conversation has the focus in Normal mode and the bar is
/// empty.
///
/// A constant so its length can be checked: the hints have to fit one row of the
/// widest terminal the client assumes, and every key that has been added has
/// meant shortening the mode keys rather than letting the line run past the bar
/// and be clipped.
///
/// **The three message affordances are what the row spends its columns on now.**
/// `+:react`, `P:pin` and `t:trans` are named here and on no other row, so each
/// one is a key a reader learns here or not at all — which is the whole reason a
/// hint exists. `dd:del` paid, because the Visual row names the same deletion as
/// `d: delete`; `A:card` and `S:acct` paid, because the chat list names both
/// (`A:card`, `S:you`) and is one `Tab` away. `::cmd` did not pay: `:pinned` and
/// `:edits` are commands, and a row that hid `:` would hide both from the reader
/// who has not learned it. `DESIGN.md` carries the arithmetic and what each pair
/// cost.
const NORMAL_HINT: &str = " i:ins  r:rep  e:edit  v:vis  /:find  ::cmd  +:react  P:pin  t:trans";

/// The conversation's hint while the chat list is hidden.
///
/// `^B:list` takes the place of `t:trans`, seven cells for seven: it is the one
/// key that brings the list back, and the chat-list row that names it is not on
/// screen. `t` still translates; this row just does not say so.
const NORMAL_HIDDEN_HINT: &str =
    " i:ins  r:rep  e:edit  v:vis  /:find  ::cmd  +:react  P:pin  ^B:list";

/// The hint while the chat list has the focus.
///
/// The two card keys are named here and nowhere else: `A` opens the contact the
/// highlight is on and `S` your own card, and both work from the conversation too,
/// which is one `Tab` away. `S` is spelled among the people, where you are one of
/// them, so `S:you`. `DESIGN.md` says so where a reader of the spec finds it.
/// `^B:hide` is the one key that hides this column; `h: conv` gave it the room.
const CHAT_LIST_HINT: &str =
    " j/k: chat  ⏎: open  Tab: pane  h: conv  A:card  S:you  p:pin  ^B:hide";

/// The hint while a selection is being made over the messages.
const VISUAL_HINT: &str = " d: delete  y: yank  s: forward  r: reply  Esc: cancel";

/// The hint while the reaction line is open.
///
/// Two answers and a way out, and nothing else: the line is one glyph, so it needs
/// no editor keys, and `Esc` is how the reader changes their mind without sending
/// anything.
const REACT_HINT: &str = " ⏎: add  -: remove  Esc: cancel";

/// The status line while the forward picker is up over a selection.
pub const FORWARD_PICKER_HINT: &str = "VISUAL  j/k: choose  ⏎: forward  Esc: cancel";

/// The hint while `:pinned` is up over the conversation.
///
/// The list's own keys: `j`/`k` walk the pins, `Enter` goes to the one under the
/// cursor, and `Esc` leaves the reader where they were.
pub const PINNED_HINT: &str = " j/k: pin  ⏎: jump  Esc: close";

/// The hint while `:edits` is up over the conversation.
///
/// The same two motions and the same way out, and no `Enter`: a revision is read,
/// not chosen.
pub const EDITS_HINT: &str = " j/k: revision  Esc: close";

/// The hint while the profile panel has the focus.
///
/// Its own row, and the reason is not cosmetic: `hint()` matches on
/// `(focus, mode)`, and a focused profile *is* a focused conversation as far as
/// that pair goes. Without this the panel would name `dd:del` and `e:edit` —
/// keys that do nothing on it, which is worse than saying nothing, because it
/// tells the reader the keys are wrong rather than that they are not shown.
///
/// `d` is named even though six of the eight rows ignore it, because the two
/// that do not are the only interaction the panel has and the hint is the only
/// place a reader learns they exist.
/// A card's own hint, and the account's.
const CARD_SELF_HINT: &str = " j/k: row  h/l: within  v: vis  y: yank  d: act  Esc: back";

/// A contact's card.
///
/// The same keys as the account's own, including `d`: three actions have no other
/// home, so this is the one card that gained a key. `yy` rather than `y` because
/// a contact's rows are read whole more often than the account's are.
const CARD_CONTACT_HINT: &str = " j/k: row  h/l: within  v: vis  y/yy: yank  d: act  Esc: back";

/// The hint while the bar holds a draft and the conversation has the focus.
///
/// A draft is a draft, and saying so is the difference between it and a message
/// that failed to send — which this program has, and which the conversation
/// draws as `[failed: …]`.
const DRAFT_HINT: &str = " ⏎ draft — i to continue, :discard";

/// The hint while the line is being typed in.
///
/// `^J` first, because it works in every terminal and needs no protocol. A
/// shifted `Enter` is the same key where the terminal volunteers the
/// distinction — `xterm` among others does not, and there a shifted `Enter`
/// arrives as a bare one, which sends. See [`crate::line::LineEditor::feed`]
/// for the limitation, which the bar does not have room to repeat.
const INSERT_HINT: &str = " ⏎: send  ^J: newline  shift+⏎: newline where supported";

/// The hint while a `:query` is being completed.
///
/// `Enter` and `Tab` are the message's own keys and they mean something else
/// for as long as this is on the row, so the row says which something.
const COMPLETION_HINT: &str = " ⇥/⏎: pick  ↑/↓: choose  Esc: close";

/// The hint while the line is in its own normal mode.
///
/// No `j`/`k`, and that is not an oversight: `vim-line` makes those history
/// navigation on a one-line buffer, and history is not built. The caret moves
/// between the lines of a message from insert mode, where `Up` and `Down` are
/// motions. See [`crate::line`]'s docs for what the crate actually does.
///
/// `gg` and `G` are here because the library has neither, and a key the line
/// answers with nothing else on screen naming it is a key the hint exists for.
/// They took the room `word` and `chg` had — the row is exactly as full as it
/// was before, which is what the length test below is for.
const LINE_NORMAL_HINT: &str =
    " i/a: ins  w/b/e  x: del  dw/cc  p: paste  gg/G: ends  ⏎: send  Esc";

/// The hint while a selection is being made inside the line.
///
/// A free consequence of the editor being a real one: line-visual gets `d` and
/// `y` because the crate implements them, and all it needs here is the hint.
const LINE_VISUAL_HINT: &str = " y: yank  d: cut  Esc: back";

/// The hint while the signed-out shell card has the focus.
///
/// The two keys the shell cards are the whole program behind, so they are the
/// only two named: there is nothing to go back to, which is also why `Esc` has
/// nowhere to land and is not on this row.
const CARD_SIGNED_OUT_HINT: &str = " ::signin  q:quit";

/// The hint while nothing has been read yet, and on the no-credentials shell.
///
/// `q` alone. It must not borrow the other shell's wording: nothing has
/// established that the session is missing, so naming `:signin` here would be
/// naming the way out of a problem the reader may not have.
const CARD_READING_HINT: &str = " q:quit";

/// The hint while a sign-in field is open.
///
/// `⏎` is the submit and `Esc` is the way out of the step, and those two are all
/// there is: the three fields are one line each, so the message row's `^J` and
/// `shift+⏎` name keys that do nothing here, and a hint that names a key which
/// does nothing tells the reader the key is broken rather than that it is not
/// shown.
const SIGNIN_FIELD_HINT: &str = " ⏎: send  Esc: cancel";

/// The hint while the sign-in flow is paused.
///
/// The one key that brings it back, and the flash beside it has already said the
/// same thing — this is the row that survives the flash expiring.
const SIGNIN_PAUSED_HINT: &str = " sign-in paused; Tab brings it back";

/// The hint while a sign-in request is on its way.
///
/// `⏎` is refused rather than silent while a request is in flight, and this is
/// what says so before the reader presses it.
const SIGNIN_WAITING_HINT: &str = " Checking… — the request is in flight";

/// The hint on the launch passphrase line.
const PASS_HINT: &str = " ⏎: unlock  Esc: leave it locked";

/// The hint on the two lines of a passphrase change.
const PASS_NEW_HINT: &str = " ⏎: next  Esc: cancel the change";

/// The hint under the result of a change.
const PASS_DONE_HINT: &str = " Esc: close";

/// The hint while the passphrase box is up.
fn pass_hint(app: &App) -> &'static str {
    match app.input.line.purpose() {
        PromptKind::Passphrase => PASS_HINT,
        PromptKind::NewPassphrase | PromptKind::RepeatPassphrase => PASS_NEW_HINT,
        _ => PASS_DONE_HINT,
    }
}

/// The columns the status line spends on the mode label and the gap after it.
///
/// The widest label the line itself can produce is `NORMAL`, and a `Confirm`
/// never shares this row with a hint, so this is one number rather than a
/// special case per label.
#[cfg(test)]
const MODE_LABEL_WIDTH: usize = 9;

/// The widest terminal the client assumes, which is what a hint is measured
/// against.
///
/// It used to be the bar's inner width instead — the hints were drawn in the bar
/// and had its two borders to themselves. They are on the status line now, where
/// the mode label shares the row, so the budget is two columns smaller and
/// nothing is gained by pretending otherwise.
#[cfg(test)]
const ASSUMED_WIDTH: usize = 80;

/// Every hint, in one list, so the width test cannot forget one.
///
/// Twenty-three entries: the design's hints and the sign-in rows. A string that is
/// width-checked by a test and displayed by nothing is the defect this list
/// exists to prevent, and it is why the count is written out rather than derived.
#[cfg(test)]
const ALL_HINTS: [&str; 23] = [
    crate::app::ATTACH_USAGE,
    NORMAL_HINT,
    NORMAL_HIDDEN_HINT,
    CHAT_LIST_HINT,
    REACT_HINT,
    PINNED_HINT,
    EDITS_HINT,
    VISUAL_HINT,
    CARD_SELF_HINT,
    CARD_CONTACT_HINT,
    CARD_SIGNED_OUT_HINT,
    CARD_READING_HINT,
    DRAFT_HINT,
    INSERT_HINT,
    COMPLETION_HINT,
    LINE_NORMAL_HINT,
    LINE_VISUAL_HINT,
    SIGNIN_FIELD_HINT,
    SIGNIN_PAUSED_HINT,
    SIGNIN_WAITING_HINT,
    PASS_HINT,
    PASS_NEW_HINT,
    PASS_DONE_HINT,
];

/// The hint for the state the screen is in.
///
/// One place, because three questions share one row: which pane has the focus,
/// what a key would do, and whether the bar holds something the reader wrote and
/// has not sent. An empty bar and a bar with a draft in it are different states,
/// and showing the mode hint over a half-written message is how a draft comes to
/// look like output.
#[must_use]
pub fn hint(app: &App) -> &'static str {
    match (app.ui.focus, app.ui.mode) {
        // The passphrase box outranks every pane: while it is up the keys are its.
        _ if app.session.pass.is_some() => pass_hint(app),
        // The sign-in surface, above every other row: it is not a pane and it is
        // not a card, so nothing about the pair describes it. The keys are the
        // field's while one is open and the flow's while it is not.
        (Focus::Input, _) if app.signin().and_then(SignIn::flow).is_some() => SIGNIN_FIELD_HINT,
        (Focus::ChatList, _) if app.signin_field().is_some() => {
            if app
                .signin()
                .and_then(SignIn::flow)
                .is_some_and(|flow| flow.waiting)
            {
                SIGNIN_WAITING_HINT
            } else {
                SIGNIN_PAUSED_HINT
            }
        }
        // The no-credentials sentence is a shell, and the shell's row names `q`.
        (Focus::Conversation, _) if app.signin().is_some() => CARD_READING_HINT,
        // Above the mode hints it specialises: while a completion is up, the
        // keys it takes mean something else, and the row has to say so.
        (Focus::Input, _) if app.completion().is_some() => COMPLETION_HINT,
        (Focus::Input, _)
            if app.input.line.purpose() == PromptKind::Command
                && app.input.line.text().split_whitespace().next() == Some("attach") =>
        {
            crate::app::ATTACH_USAGE
        }
        // The reaction line names the two things `Enter` can mean there, because
        // `Enter` is the one key whose meaning changes with the prompt.
        (Focus::Input, _) if app.input.line.purpose() == PromptKind::React => REACT_HINT,
        (Focus::Input, _) if app.input.line.purpose().is_buffer() => {
            match app.input.line.status() {
                "VISUAL" => LINE_VISUAL_HINT,
                "NORMAL" => LINE_NORMAL_HINT,
                _ => INSERT_HINT,
            }
        }
        (Focus::ChatList, _) => CHAT_LIST_HINT,
        // Before the conversation's own arms, and matched on the pane as well as
        // the mode: a card is in the right-hand column with the focus on it, so
        // without this the pair below would answer for it. Two rows, because the
        // two subjects do not have the same keys.
        (Focus::Conversation, Mode::Normal) if app.ui.pane.is_profile() => match app.card_subject()
        {
            crate::card::CardSubject::SelfAccount => match app.session.account {
                // The signed-out shell has no rows to move over and no draft to
                // continue, so its row names the command that fixes it and `q`.
                AccountState::Unavailable(_) => CARD_SIGNED_OUT_HINT,
                // Nothing read yet is not the same as nothing there: it must not
                // borrow the other shell's wording.
                AccountState::Unfetched => CARD_READING_HINT,
                AccountState::Known(_) => CARD_SELF_HINT,
            },
            crate::card::CardSubject::Contact(_) => CARD_CONTACT_HINT,
        },
        (Focus::Conversation, Mode::Visual) => VISUAL_HINT,
        (Focus::Conversation, Mode::Normal) if !app.open_draft_text().is_empty() => DRAFT_HINT,
        (Focus::Conversation, Mode::Normal) if app.ui.chat_list_hidden => NORMAL_HIDDEN_HINT,
        (Focus::Conversation, Mode::Normal) => NORMAL_HINT,
        // The two states that say nothing, and both say it for the same reason.
        // A confirmation outranks every hint on the status line, so the prompt's
        // own sentence is what is drawn and the confirm arm is reached by
        // nothing — it used to return a row, which meant a string was
        // width-checked by a test and displayed by no one. A command or a search
        // line has no keys to name either: they are a line the reader is typing
        // into, and the line answers for itself.
        (Focus::Input, _) | (Focus::Conversation, Mode::Confirm) => "",
    }
}

/// The word the status line names the mode with.
///
/// The line's own when the line has the focus, because the line has a mode of
/// its own and it is not the conversation's: being on the line is no longer the
/// whole of what the line is doing.
#[must_use]
pub fn mode_label(app: &App) -> &'static str {
    match (app.ui.focus, app.ui.mode) {
        (Focus::Input, _) if app.input.line.purpose().is_buffer() => {
            match app.input.line.status() {
                "VISUAL" => Mode::Visual.label(),
                "NORMAL" => Mode::Normal.label(),
                _ => "INSERT",
            }
        }
        (Focus::Input, _) => "INSERT",
        // Named rather than wildcarded. A wildcard here is right until the day a
        // second pane of the right-hand column can be in Visual or Confirm, and
        // by then it is a label a reader has been misreading.
        (Focus::Conversation, Mode::Visual) => Mode::Visual.label(),
        (Focus::Conversation, Mode::Confirm) => Mode::Confirm.label(),
        (Focus::ChatList, _) | (Focus::Conversation, Mode::Normal) => Mode::Normal.label(),
    }
}

/// How many content rows the bar takes.
///
/// One, unless the line has the focus and there is more than one row of draft to
/// show: a hint or a dimmed draft the reader is not typing in is one row, and a
/// bar that took six of them for a one-line message would be taking them from
/// the conversation for nothing.
#[must_use]
pub fn content_rows(app: &App, width: u16) -> usize {
    if app.ui.focus != Focus::Input || app.input.line.text().is_empty() {
        return 1;
    }

    crate::wrap::wrap_keeping_whitespace(app.input.line.text(), width)
        .len()
        .clamp(1, INPUT_MAX_ROWS)
}

/// The title on the bar while the reader is composing, or while there is a draft
/// they are not composing.
///
/// The chat's name rather than the prompt's alone, because the one thing a reader
/// cannot work out from the bar itself is where the words in it will be sent —
/// each conversation keeps its own draft, so the draft no longer names one. A
/// reply says what it answers, because a reply the reader cannot see the target
/// of is a reply they have to guess at.
#[must_use]
pub fn title(app: &App) -> String {
    // A sign-in field names itself whatever the focus is, the draft row included:
    // the step survives a `Tab` away from it, and a bar that said `draft` on the
    // way back would have stopped naming the field the reader is about to answer.
    match app.input.line.purpose() {
        PromptKind::Phone => " Phone ".to_owned(),
        PromptKind::Code => " Login code ".to_owned(),
        PromptKind::Password => " Password ".to_owned(),
        PromptKind::Passphrase => " Passphrase ".to_owned(),
        PromptKind::NewPassphrase => " New passphrase ".to_owned(),
        PromptKind::RepeatPassphrase => " Repeat passphrase ".to_owned(),
        _ => match (
            app.ui.focus,
            app.input.line.purpose(),
            app.input.line.is_empty(),
        ) {
            (Focus::Input, PromptKind::Message, _) => match app.open_chat_name() {
                Some(name) => format!(" Message to {name} "),
                None => " Message ".to_owned(),
            },
            (Focus::Input, PromptKind::Reply, _) => " Reply ".to_owned(),
            (Focus::Input, PromptKind::Edit, _) => " Edit ".to_owned(),
            (Focus::Input, PromptKind::React, _) => " Reaction ".to_owned(),
            (Focus::Input, PromptKind::Command, _) => " Command ".to_owned(),
            (Focus::Input, PromptKind::Search, _) => " Find ".to_owned(),
            (Focus::Input, PromptKind::NewChat, _) => " New chat ".to_owned(),
            (Focus::Input, PromptKind::GlobalSearch, _) => " Search ".to_owned(),
            (_, _, false) => " draft ".to_owned(),
            _ => " Input ".to_owned(),
        },
    }
}

pub fn render(app: &App, area: Rect, frame: &mut Frame<'_>) {
    let focused = app.ui.focus == Focus::Input;

    // The columns and rows the text has, which is the area less the border.
    let width = area.width.saturating_sub(2).max(1);
    let height = usize::from(area.height).saturating_sub(2).max(1);

    let mode = app.ui.input_bidi();
    let prefix = app.prompt_prefix();
    // The prefix sits in front of the first row, so the rows are cut for the
    // columns that are left over once it is drawn.
    let lead_columns = u16::try_from(columns(prefix)).unwrap_or(u16::MAX);
    let laid_out = app
        .input
        .line
        .laid_out_in(width.saturating_sub(lead_columns).max(1), mode);
    let first = laid_out.first_row(height);

    let lines: Vec<Line> = laid_out
        .rows
        .iter()
        .enumerate()
        .skip(first)
        .take(height)
        .map(|(row, range)| {
            // The `:` or `/` goes in front of the first row only: it names the
            // whole line, and a reader who types two of them has a question
            // rather than a command.
            let lead = if row == 0 && !prefix.is_empty() {
                Some(prefix)
            } else {
                None
            };
            body_row(app, range, row == laid_out.row, focused, lead, mode)
        })
        .collect();

    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(border(app))
            .title(title(app)),
    );

    frame.render_widget(paragraph, area);

    if let Some(version) = app.ui.update.indicator_version() {
        let label = format!("televim {version} available — :update");
        let width = u16::try_from(columns(&label)).unwrap_or(u16::MAX);
        let x = area.right().saturating_sub(2).saturating_sub(width);
        let y = area.bottom().saturating_sub(1);
        frame.render_widget(
            Paragraph::new(Span::styled(label, app.ui.theme.text_dim)),
            Rect::new(x, y, width, 1),
        );
    }

    // The caret is painted by `body_row`, into the buffer, as an ordinary cell.
    //
    // It used to be asked of the terminal with `set_cursor_position`, and the two
    // are not the same thing. A terminal cursor has exactly one shape, and this
    // program needs two: a block while the line is being composed and a hollow in
    // the line's own Normal mode. Asking for a block gave a filled block in both,
    // so the state the reader is most often in was the one that was wrong. It also
    // cannot be tested: `TestBackend` does not model a terminal cursor at all, so
    // a painted caret is a cell an assertion can look at and a real one is not.
}

/// Where the caret's style goes when the terminal draws the row reversed, as a
/// byte offset.
///
/// The terminal keeps a cell's background at the cell it was emitted in, while
/// it moves the glyphs of a right-to-left run within the run. So a style laid on
/// the caret's own byte paints the wrong side of a reversed word. The style goes
/// on the emitted cell whose index is the caret's visual column, and the
/// background lands where the caret is drawn. The emitted order is the row as
/// stored under [`BidiMode::Terminal`], and the words in reverse order under
/// [`BidiMode::Words`]; under the terminal's own base direction, left-to-right.
fn emitted_caret(
    text: &str,
    range: &Range<usize>,
    at: usize,
    mode: BidiMode,
    whole_run: bool,
) -> usize {
    if whole_run {
        return mirrored_caret(text, range, at);
    }
    let column = line::caret_visual_column(text, range, at, mode, bidi::base_direction(text));
    let emitted = match mode {
        BidiMode::Words => bidi::permuted_in(mode, text, range.clone(), bidi::base_direction(text)),
        _ => vec![bidi::Chunk {
            logical: range.clone(),
            cells: columns(&text[range.clone()]),
        }],
    };

    let mut cells = 0;
    for chunk in &emitted {
        let Some(piece) = text.get(chunk.logical.clone()) else {
            continue;
        };
        for (offset, cluster) in crate::grapheme::clusters(piece) {
            let width = columns(cluster);
            if column < cells + width {
                return chunk.logical.start + offset;
            }
            cells += width;
        }
    }
    range.end
}

/// Boundaries between the row's clusters, in `text` coordinates, with the row's
/// end appended so a caret or a selection one past the last cluster has an index.
fn cluster_boundaries(text: &str, range: &Range<usize>) -> Vec<usize> {
    let mut boundaries: Vec<usize> = crate::grapheme::clusters(&text[range.clone()])
        .map(|(offset, _)| range.start + offset)
        .collect();
    boundaries.push(range.end);
    boundaries
}

/// Where the caret's style goes when the focused right-to-left row is emitted as
/// one run. A `·` does not end a run on kitty, so the terminal reverses the whole
/// row: cluster `i` is drawn in the cell of emitted cluster `n - 1 - i`, and a
/// style laid on the text's own byte lands on a different letter. Mirror the
/// cluster index so the style follows the glyph the caret is on. Assumes the
/// one-cell clusters Arabic and Persian use.
fn mirrored_caret(text: &str, range: &Range<usize>, at: usize) -> usize {
    let boundaries = cluster_boundaries(text, range);
    let n = boundaries.len() - 1;
    let i = boundaries
        .iter()
        .rposition(|&start| start <= at)
        .unwrap_or(0);
    boundaries[n.saturating_sub(1).saturating_sub(i)]
}

/// A selection's style has the same problem as the caret's: kitty leaves it on
/// the emitted cell while the glyph moves. Selected clusters `[a, z)` are drawn
/// in emitted clusters `[n - z, n - a)`, so mirror the range too.
fn mirrored_selection(text: &str, range: &Range<usize>, selected: &Range<usize>) -> Range<usize> {
    let boundaries = cluster_boundaries(text, range);
    let n = boundaries.len() - 1;
    let index = |at: usize| {
        boundaries
            .iter()
            .rposition(|&start| start <= at)
            .unwrap_or(0)
    };
    boundaries[n.saturating_sub(index(selected.end))]
        ..boundaries[n.saturating_sub(index(selected.start))]
}

/// One row of the draft.
///
/// The text, the selection and the caret are [`text_row`]'s, because a card row
/// wants the same three and doing them here alone is how two panels come to
/// disagree about what a selection looks like. Only the prompt's prefix is this
/// panel's.
///
/// Which of [`text_row`]'s two entry points paints the row is
/// [`BidiMode`]'s answer, and it is the same one the conversation panel asks:
/// under [`BidiMode::Visual`] the row is drawn in the order it is read, by way of
/// the pieces [`bidi::visual_row_in`] names, and the caret and the selection are
/// marked on the piece that owns them rather than on a column. Under the default
/// the row is handed over as it is stored and the terminal's shaper reverses the
/// run, which is why the two paths have to agree about everything else — the
/// match, the selection's ink, and the caret as a style overlay rather than a
/// cell of its own.
///
/// The prefix is **not** permuted with it. `: ` and `/` name the line rather
/// than belonging to it, which is the same reason a message's sender tag and
/// clock are left alone: a row that read its own prompt right-to-left would be a
/// prompt in the wrong place.
fn body_row<'a>(
    app: &'a App,
    range: &Range<usize>,
    caret_row: bool,
    focused: bool,
    lead: Option<&'a str>,
    mode: BidiMode,
) -> Line<'a> {
    let text = app.input.line.text();
    // `render` cut the rows for the columns the prefix leaves, so the row is
    // already the body.
    let mut spans = Vec::new();
    if let Some(lead) = lead {
        spans.push(Span::styled(lead, app.ui.theme.text_dim));
    }

    // The focused bar draws `·` for spaces, which does not end a right-to-left
    // run on kitty: the whole row is one run and the terminal reverses it. The
    // caret and a selection must then be mirrored onto the emitted cells, the
    // same way the words themselves are. An unfocused draft keeps real spaces
    // and so keeps the per-run, per-word mapping.
    let whole_run =
        focused && mode == BidiMode::Terminal && bidi::base_direction(text) == bidi::Direction::Rtl;

    let row = text_row::TextRow {
        text,
        range: range.clone(),
        // A draft is not a search result: `/` searches the window and the server,
        // never the line the reader is typing in.
        matched: false,
        selected: if whole_run {
            app.input
                .line
                .selection()
                .map(|selected| mirrored_selection(text, range, &selected))
        } else {
            app.input.line.selection()
        },
        // The bar is never reversed, so the caret is its own style rather than a
        // hole in a row of reverse video. It needs the focus as well as the row:
        // a caret on a draft nobody is typing into is a promise the program does
        // not keep.
        caret: (focused && caret_row).then(|| match mode {
            BidiMode::Terminal | BidiMode::Words => {
                emitted_caret(text, range, app.input.line.caret(), mode, whole_run)
            }
            BidiMode::Visual => text_row::visual_caret(text, range, app.input.line.caret()),
        }),
        reversed: false,
        // A password is Telegram's secret rather than the reader's draft, and it
        // is the only prompt that conceals — see [`crate::line::LineEditor::concealed`].
        concealed: app.input.line.concealed(),
        // `status()` rather than a mode of this panel's own, because the line's
        // mode is the line's and the bar already reads it to pick its hint.
        ink: text_row::Ink::draft(&app.ui.theme, focused, app.input.line.status() == "NORMAL"),
    };

    spans.extend(match mode {
        // The pieces are slices of the **text** and the row's range is too, so a
        // row that does not begin at zero is permuted the same way a message row
        // is — which is why this asks `visual_row_in` and not `visual_row`.
        BidiMode::Visual | BidiMode::Words => {
            // The direction is the draft's, asked per row for the same reason
            // the conversation panel asks it per row: `Direction` is neither
            // `Copy` nor `Clone`, so a frame's one answer cannot be handed to
            // every row of it. What *is* shared across the rows is the wrap —
            // `laid_out_in` cut them once, above, and a row is a slice of that.
            let base = bidi::base_direction(text);
            text_row::spans_permuted(&row, &bidi::permuted_in(mode, text, range.clone(), base))
        }
        BidiMode::Terminal => text_row::spans(&row),
    });

    // Only the caller knows why the line is open, so only the caller supplies
    // the words. An empty line has no cell of its own for the caret, which is
    // why the helper paints one on the placeholder's first character.
    if focused
        && caret_row
        && app.input.line.text().is_empty()
        && matches!(app.input.line.purpose(), PromptKind::React)
    {
        spans.extend(text_row::placeholder(
            "One emoji only.",
            &app.ui.theme,
            row.ink.caret,
        ));
    }

    Line::from(spans)
}

/// The border style.
///
/// The bar does not take the focus visually, it *is* the focus, so it is the
/// one pane whose border is on exactly when the line is.
fn border(app: &App) -> Style {
    if app.ui.focus == Focus::Input {
        app.ui.theme.border_focused
    } else {
        app.ui.theme.border
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Modifier;

    /// The whole frame, drawn into an in-memory terminal.
    fn screen(app: &App, width: u16, height: u16) -> Buffer {
        let mut terminal =
            Terminal::new(TestBackend::new(width, height)).expect("the test backend builds");
        terminal
            .draw(|frame| app.render(frame))
            .expect("the frame draws");

        terminal.backend().buffer().clone()
    }

    /// Sends one keystroke to the application, as the reader would.
    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    /// Sends `code` with control held, as `Ctrl+J` arrives.
    fn press_ctrl(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::CONTROL));
    }

    /// Types `text` one character at a time.
    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            press(app, KeyCode::Char(character));
        }
    }

    /// Types `text`, leaves the line, and comes back to the conversation.
    fn drafted(app: &mut App, text: &str) {
        press(app, KeyCode::Char('i'));
        type_text(app, text);
        press(app, KeyCode::Esc);
        press(app, KeyCode::Esc);
    }

    /// Everything the screen says, as one string, so a test can look for a
    /// phrase without caring which row or column it landed in.
    fn flat(buffer: &Buffer) -> String {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The rows the screen draws, top to bottom, with the borders left on.
    fn rows_of(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    /// The row the bar's top border is on, which is the row carrying its title.
    ///
    /// Found on the screen rather than computed from the layout, because the
    /// question this answers is whether the layout gave the bar the rows the
    /// wrapper asked for — a `Length` that was not honoured is invisible to any
    /// test of the number.
    fn bar_top(rows: &[String]) -> usize {
        rows.iter()
            .position(|row| row.contains("Message to"))
            .expect("the bar draws a title, and this one is a message's")
    }

    /// The row the bar's top border is on while it holds a draft nobody is
    /// typing in, which titles itself a draft rather than a message.
    fn draft_top(rows: &[String]) -> usize {
        rows.iter()
            .position(|row| row.contains(" draft "))
            .expect("the bar marks a draft, and this is one")
    }

    /// The row the bar's top border is on while the reaction line is open.
    fn reaction_top(rows: &[String]) -> usize {
        rows.iter()
            .position(|row| row.contains(" Reaction "))
            .expect("the reaction bar draws its title")
    }

    // ---- the hints -------------------------------------------------------

    /// Every hint has to fit the row it is drawn on beside the mode label, and a
    /// hint longer than that is clipped mid-word — which reads as a bug rather
    /// than as a hint. The list is a constant so adding a hint without measuring
    /// it does not compile.
    #[test]
    fn every_hint_fits_the_row_they_are_drawn_on() {
        for hint in ALL_HINTS {
            assert!(
                hint.chars().count() <= ASSUMED_WIDTH - MODE_LABEL_WIDTH,
                "the hint is {} columns, and the status line has {}: {hint:?}",
                hint.chars().count(),
                ASSUMED_WIDTH - MODE_LABEL_WIDTH
            );
        }
    }

    /// The two card keys are bound on **both** panes and named on the chat list's
    /// row alone: the conversation's row spends its columns on the keys nothing
    /// else on the screen names — `+:react`, `P:pin`, `t:trans` — and the list is
    /// one `Tab` away. [`DESIGN.md`] holds the arithmetic. A hint that fits
    /// perfectly and is silent about a key the reader just bound is what no width
    /// check catches, so the row that does name them is asserted.
    #[test]
    fn the_chat_list_names_the_card_keys_that_work_on_both_panes() {
        for key in ["A:card", "S:you"] {
            assert!(CHAT_LIST_HINT.contains(key), "{key:?} is missing from it");
        }
    }

    /// A hint that names a key nothing else on the screen names is a hint that
    /// has to be there, so `dw`, `cc`, `w` and `gg`/`G` are asserted on
    /// individually — a test that only measures length would pass on a hint that
    /// had lost them. `gg` and `G` are the wrapper's own rather than the
    /// library's, so nothing else on the screen names them.
    #[test]
    fn the_line_hints_name_the_keys_the_line_and_nothing_else_answers() {
        for key in ["i/a", "w/b/e", "x", "dw", "cc", "p", "gg", "G", "⏎", "Esc"] {
            assert!(
                LINE_NORMAL_HINT.contains(key),
                "{key:?} is bound in the line and nowhere else, and the hint has dropped it"
            );
        }
        for key in ["y", "d", "Esc"] {
            assert!(LINE_VISUAL_HINT.contains(key), "{key:?} is missing from it");
        }
    }

    /// The key that brings a hidden list back is named on the row the reader
    /// is looking at, and the shown list's row names the key that hides it.
    #[test]
    fn the_hide_key_is_named_on_the_row_of_the_pane_it_changes() {
        let mut app = App::mock();
        assert_eq!(hint(&app), NORMAL_HINT);

        app.ui.chat_list_hidden = true;
        assert_eq!(hint(&app), NORMAL_HIDDEN_HINT);
        assert!(NORMAL_HIDDEN_HINT.contains("^B:list"));
        assert!(CHAT_LIST_HINT.contains("^B:hide"));
    }

    #[test]
    fn a_held_line_says_what_its_own_mode_does() {
        let mut app = App::mock();

        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "hi");
        assert_eq!(
            hint(&app),
            INSERT_HINT,
            "insert: how to send, and how to stay"
        );
        assert_eq!(
            mode_label(&app),
            "INSERT",
            "and the line names its own mode"
        );

        press(&mut app, KeyCode::Esc);
        assert_eq!(hint(&app), LINE_NORMAL_HINT, "the line's own normal mode");
        assert_eq!(mode_label(&app), Mode::Normal.label());

        press(&mut app, KeyCode::Char('v'));
        assert_eq!(hint(&app), LINE_VISUAL_HINT, "and a selection inside it");
        assert_eq!(mode_label(&app), Mode::Visual.label());
    }

    /// A popup that silently takes `Enter` away is a key answering a different
    /// question than the reader asked, so the row names the keys it takes — and
    /// goes back to the insert hint the moment it is closed.
    #[test]
    fn the_status_line_says_the_completion_has_those_keys() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        assert_eq!(hint(&app), INSERT_HINT);

        type_text(&mut app, ":cr");
        assert_eq!(hint(&app), COMPLETION_HINT, "the popup names its keys");

        press(&mut app, KeyCode::Esc);
        assert_eq!(hint(&app), INSERT_HINT, "and the row goes back");
    }

    /// A reaction line's `Enter` is not the message's `Enter`, so the row says what
    /// it means here. The refusal is the status line's and takes the row while the
    /// line stays open — the pair the reader has to see together.
    #[test]
    fn the_reaction_line_names_its_two_answers() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('+'));
        assert_eq!(hint(&app), REACT_HINT);
        assert_eq!(
            title(&app),
            " Reaction ",
            "and the bar is titled for what it is for"
        );

        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status_text(), "Type one emoji to react.");
        assert_eq!(
            hint(&app),
            REACT_HINT,
            "the hint is what the refusal's row goes back to"
        );
    }

    /// An operator waiting for its motion is still editing, so the bar keeps
    /// saying so — and the mode names the operator, which is the only place a
    /// reader learns they have half-typed a `d`.
    #[test]
    fn an_operator_waiting_for_its_motion_is_still_editing() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "hello");
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('d'));

        assert_eq!(app.input.line.status(), "d...");
        assert_ne!(mode_label(&app), Mode::Normal.label());
    }

    // ---- what is on the bar ----------------------------------------------

    #[test]
    fn an_unfocused_bar_marks_a_draft_as_one() {
        let mut app = App::mock();
        drafted(&mut app, "half a th");

        let shown = flat(&screen(&app, 80, 24));

        assert!(shown.contains("half a th"), "the draft is on show");
        assert!(
            shown.contains("draft"),
            "and it is marked, or it is indistinguishable from a failed send: {shown}"
        );
    }

    #[test]
    fn an_unfocused_bar_with_nothing_in_it_says_it_is_empty() {
        let app = App::mock();
        let shown = flat(&screen(&app, 80, 24));

        assert!(shown.contains("i:ins"), "the mode hint is on show");
        assert!(!shown.contains("draft"), "and nothing claims to be a draft");
    }

    /// A draft is a draft whether or not the reader is typing in it, so the
    /// focused one is on show too. The spaces are dots, because that is what the
    /// bar draws while the line has the focus.
    #[test]
    fn a_draft_is_shown_while_the_line_is_focused_too() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "half a th");

        assert!(flat(&screen(&app, 80, 24)).contains("half·a·th"));
    }

    #[test]
    fn an_empty_reaction_line_draws_a_placeholder() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('+'));

        let rows = rows_of(&screen(&app, 80, 24));
        let top = reaction_top(&rows);

        assert!(
            rows[top + 1].contains("One emoji only."),
            "the empty line says what it takes: {:?}",
            rows[top + 1]
        );
    }

    #[test]
    fn the_reaction_placeholder_is_dim() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('+'));

        let buffer = screen(&app, 80, 24);
        let top = reaction_top(&rows_of(&buffer)) as u16 + 1;
        let dim = app.ui.theme.text_dim.fg.expect("the dim token has an ink");

        for x in 1..=15 {
            assert_eq!(
                buffer[(x, top)].fg,
                dim,
                "the placeholder cell at {x} is dim"
            );
        }
    }

    #[test]
    fn the_reaction_placeholder_vanishes_on_the_first_character() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('+'));
        type_text(&mut app, "a");

        assert!(!app.input.line.text().is_empty(), "the line holds a glyph");
        let shown = flat(&screen(&app, 80, 24));
        assert!(
            !shown.contains("One emoji only."),
            "the placeholder is gone: {shown}"
        );
    }

    #[test]
    fn the_reaction_caret_stays_at_the_start_of_the_line() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('+'));

        let buffer = screen(&app, 80, 24);
        let top = reaction_top(&rows_of(&buffer)) as u16;
        let found = carets(&buffer, top);

        assert_eq!(found.len(), 1, "one caret on the empty line: {found:?}");
        assert_eq!(found[0].0, 1, "the caret is in the first inner column");
        assert_eq!(
            buffer[(found[0].0, found[0].1)].symbol(),
            "O",
            "the placeholder's first character is on the caret's cell"
        );
    }

    #[test]
    fn an_empty_message_line_draws_no_placeholder() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));

        let buffer = screen(&app, 80, 24);
        let rows = rows_of(&buffer);
        let top = bar_top(&rows);

        let inside = rows[top + 1].chars().skip(1);
        assert!(
            inside
                .take(rows[top + 1].chars().count() - 2)
                .all(char::is_whitespace),
            "an empty message line draws no text: {:?}",
            rows[top + 1]
        );
        assert!(!flat(&buffer).contains("One emoji only."));
    }

    // ---- the draft's subject --------------------------------------------

    /// A draft keeps its own conversation now, so the bar alone no longer says
    /// where the words in it will be sent. The title has to.
    #[test]
    fn the_title_names_the_conversation_a_message_would_be_sent_to() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(title(&app), " Reply ", "a reply says what it answers");

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('i'));

        let title = title(&app);
        assert!(
            title.contains("Message to"),
            "a message names its chat: {title:?}"
        );
        assert!(
            title.contains("Ada Lovelace"),
            "by the chat's name and not by a number: {title:?}"
        );
    }

    #[test]
    fn an_unfocused_bar_titles_itself_a_draft() {
        let mut app = App::mock();
        drafted(&mut app, "half a th");

        assert_eq!(title(&app), " draft ", "and the mark is in the title");
    }

    // ---- the height ------------------------------------------------------

    #[test]
    fn an_unfocused_draft_is_one_row_whatever_its_length() {
        let mut app = App::mock();
        drafted(&mut app, "one\ntwo\nthree\nfour");

        assert_eq!(
            content_rows(&app, 78),
            1,
            "a draft the reader is not typing in is one row; the height is for the caret"
        );
    }

    #[test]
    fn a_held_draft_grows_the_bar_a_row_at_a_time() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "one");
        assert_eq!(content_rows(&app, 78), 1);

        press_ctrl(&mut app, KeyCode::Char('j'));
        type_text(&mut app, "two");
        assert_eq!(content_rows(&app, 78), 2);

        press_ctrl(&mut app, KeyCode::Char('j'));
        type_text(&mut app, "three");
        assert_eq!(content_rows(&app, 78), 3);
    }

    #[test]
    fn a_draft_stops_growing_at_the_ceiling() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        for line in 0..20 {
            if line > 0 {
                press_ctrl(&mut app, KeyCode::Char('j'));
            }
            type_text(&mut app, "a line");
        }

        assert_eq!(
            content_rows(&app, 78),
            INPUT_MAX_ROWS,
            "the conversation is what the reader is reading past this"
        );
    }

    /// The arithmetic rather than the rectangle is not enough: a `Length` the
    /// layout did not honour is invisible to any test of the number, so this
    /// looks for the rows on the screen.
    #[test]
    fn a_taller_bar_costs_the_conversation_its_rows() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "one");
        press_ctrl(&mut app, KeyCode::Char('j'));
        type_text(&mut app, "two");
        press_ctrl(&mut app, KeyCode::Char('j'));
        type_text(&mut app, "three");

        let rows = rows_of(&screen(&app, 80, 24));
        let top = bar_top(&rows);

        assert_eq!(content_rows(&app, 78), 3);
        assert!(
            rows[top].contains("Message to"),
            "the bar's title is on its top border: {:?}",
            rows[top]
        );
        for (below, draft) in ["one", "two", "three"].into_iter().enumerate() {
            assert!(
                rows[top + 1 + below].contains(draft),
                "{draft:?} is drawn on row {}: {:?}",
                top + 1 + below,
                rows[top + 1 + below]
            );
        }
        assert!(
            rows[top + 4].contains("─"),
            "and the bar is closed below its three rows: {:?}",
            rows[top + 4]
        );
    }

    // ---- the spaces -------------------------------------------------------

    /// A space is a cell that paints nothing, and a caret on a blank cell is a
    /// bar on a blank cell — so a key that typed one looked like a key that did
    /// nothing at all. The bar has to show it.
    #[test]
    fn a_space_being_typed_is_drawn_as_a_dot() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "a b");

        let rows = rows_of(&screen(&app, 80, 24));
        let top = bar_top(&rows);

        assert!(
            rows[top + 1].contains("a·b"),
            "the space between the words is on show: {:?}",
            rows[top + 1]
        );
    }

    /// The cells of the bar that carry a caret, as `(x, y, modifier)`.
    ///
    /// A painted caret is an ordinary cell with a modifier on it, which is the
    /// whole reason it is painted: this is a thing an assertion can find, and a
    /// terminal cursor is not a thing at all in a `TestBackend` buffer.
    fn carets(buffer: &Buffer, top: u16) -> Vec<(u16, u16, Modifier)> {
        let mut found = Vec::new();
        for y in top..buffer.area.height {
            for x in 0..buffer.area.width {
                let modifier = buffer[(x, y)].modifier;
                if modifier.contains(Modifier::REVERSED) || modifier.contains(Modifier::UNDERLINED)
                {
                    found.push((x, y, modifier));
                }
            }
        }
        found
    }

    /// The design's rule, in the one place it used to be untestable. The line
    /// asks the terminal for nothing; it paints a block while it is being
    /// composed, and that block is a cell in the buffer.
    #[test]
    fn a_line_being_composed_paints_its_caret_as_a_reversed_cell() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "hi");

        let buffer = screen(&app, 80, 24);
        let top = bar_top(&rows_of(&buffer)) as u16;
        let found = carets(&buffer, top);

        assert_eq!(found.len(), 1, "one caret, on one cell: {found:?}");
        assert!(
            found[0].2.contains(Modifier::REVERSED),
            "an insert caret is a block: {:?}",
            found[0].2
        );
        // One past the last character, because that is where a reader types.
        assert_eq!(
            found[0].0, 3,
            "the draft is drawn at column 1, so this is its end"
        );
    }

    /// The `:` prefix names the command line and must not eat the first thing
    /// typed after it: the first character is visible in the column after the
    /// prefix, the caret is painted just past it, and a second one is visible too.
    #[test]
    fn command_prefix_does_not_hide_first_keystroke() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char(':'));
        type_text(&mut app, "q");

        let buffer = screen(&app, 80, 24);
        let rows = rows_of(&buffer);
        let prompt = rows
            .iter()
            .position(|row| row.starts_with("│:"))
            .expect("the command line draws its prefix on the bar's first row");
        let top = (prompt - 1) as u16;

        assert!(
            rows[prompt].starts_with("│:q"),
            "the first typed character is visible after the prefix: {:?}",
            rows[prompt]
        );
        let found = carets(&buffer, top);
        assert_eq!(found.len(), 1, "one caret, on one cell: {found:?}");
        assert!(
            found[0].2.contains(Modifier::REVERSED) && found[0].0 == 3,
            "the caret is painted just past the typed character: {found:?}"
        );

        type_text(&mut app, "w");
        let rows = rows_of(&screen(&app, 80, 24));
        assert!(
            rows[prompt].starts_with("│:qw"),
            "a second character is visible too: {:?}",
            rows[prompt]
        );
    }

    /// The two carets are two shapes, which is the reason neither of them asks
    /// the terminal for one: a terminal cursor is a block in both modes, and the
    /// mode the reader is most often in is the one that was wrong.
    #[test]
    fn the_line_in_its_own_normal_mode_marks_its_caret_rather_than_reversing_it() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "hi");
        press(&mut app, KeyCode::Esc);

        let buffer = screen(&app, 80, 24);
        let top = bar_top(&rows_of(&buffer)) as u16;
        let found = carets(&buffer, top);

        assert_eq!(found.len(), 1, "one caret, on one cell: {found:?}");
        assert!(
            found[0].2.contains(Modifier::UNDERLINED) && !found[0].2.contains(Modifier::REVERSED),
            "a normal caret marks its cell rather than filling it: {:?}",
            found[0].2
        );
    }

    /// A caret the reader cannot move is a decoration, and this is the first
    /// thing that can say it is not one.
    #[test]
    fn a_caret_moves_when_the_caret_moves() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "hi");

        let buffer = screen(&app, 80, 24);
        let top = bar_top(&rows_of(&buffer)) as u16;
        let before = carets(&buffer, top)[0].0;

        press(&mut app, KeyCode::Left);

        let buffer = screen(&app, 80, 24);
        let after = carets(&buffer, top)[0].0;

        assert_eq!(
            after,
            before - 1,
            "one cell back, and the cell moved with it"
        );
    }

    /// A bar nobody is typing in is read, not edited, so it has no caret to
    /// show — a caret on a draft the reader cannot type into is a promise the
    /// program does not keep.
    #[test]
    fn a_draft_nobody_is_typing_in_has_no_caret() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "hi");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);

        let buffer = screen(&app, 80, 24);
        let top = draft_top(&rows_of(&buffer)) as u16;

        assert!(
            carets(&buffer, top).is_empty(),
            "a draft is not being edited"
        );
    }

    /// The case with nothing else on the bar to go on: a draft of spaces has no
    /// visible character in it at all, so without the dot the reader cannot tell
    /// the key was entered from the key being dropped.
    #[test]
    fn a_draft_of_nothing_but_spaces_is_not_an_empty_bar() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "   ");

        let rows = rows_of(&screen(&app, 80, 24));
        let top = bar_top(&rows);

        assert!(
            rows[top + 1].contains("···"),
            "three spaces are three dots: {:?}",
            rows[top + 1]
        );
    }

    /// A draft nobody is typing in is read before it is sent, and it is read as
    /// prose. The conversation is prose too, and it gets no dots.
    #[test]
    fn a_draft_nobody_is_typing_in_keeps_its_spaces_as_they_are() {
        let mut app = App::mock();
        drafted(&mut app, "half  a th");

        let rows = rows_of(&screen(&app, 80, 24));
        let top = draft_top(&rows);

        assert!(
            rows[top + 1].contains("half  a th"),
            "the draft is on show as it was typed: {:?}",
            rows[top + 1]
        );
        assert!(
            !rows[top + 1].contains('·'),
            "and nothing marks it: {:?}",
            rows[top + 1]
        );
    }

    /// The dot has to be the cell the space already had. One column more or
    /// less and the caret and the wrap drift away from what is drawn — the
    /// arithmetic the caret position is computed from is in [`App`] and in
    /// [`crate::line`], and this is what keeps the drawing inside it.
    #[test]
    fn a_dot_takes_the_space_s_own_column_and_no_other() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "a b ");

        let rows = rows_of(&screen(&app, 80, 24));
        let top = bar_top(&rows);
        let drawn = rows[top + 1]
            .trim()
            .trim_start_matches('│')
            .trim_end_matches('│')
            .trim_end();

        assert_eq!(
            drawn.chars().count(),
            app.input.line.text().chars().count(),
            "two spaces are two columns, and the trailing one is on show: {drawn:?}"
        );
    }

    // ---- the draft's direction ---------------------------------------------

    /// The interior of the bar's content row `y`, without its borders.
    fn bar_body(buffer: &Buffer, y: u16) -> String {
        (1..buffer.area.width - 1)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// A draft is written in a direction, and under [`BidiMode::Visual`] it is
    /// drawn in that direction: the glyph the reader reads first is drawn first,
    /// which on a right-to-left draft is its **leftmost**.
    ///
    /// The bar and the conversation panel now go through the same three
    /// functions — `bidi::base_direction`, `bidi::visual_row_in` and
    /// `text_row::spans_permuted` — so a right-to-left draft and a right-to-left
    /// message of the same words come out in the same order, which is what "the
    /// bar draws a draft by the same rules as an incoming message" has to mean.
    ///
    /// `TestBackend` has no bidi shaper, so this exercises the
    /// [`BidiMode::Visual`] path and says nothing about the default one — see
    /// `docs/known-gaps.md`.
    #[test]
    fn a_right_to_left_draft_is_drawn_in_the_order_it_is_read() {
        const DRAFT: &str = "שלום";

        let mut app = App::mock().with_bidi(BidiMode::Visual);
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, DRAFT);

        let buffer = screen(&app, 80, 24);
        let top = bar_top(&rows_of(&buffer)) as u16;
        let drawn = bar_body(&buffer, top + 1);
        // The caret's own cell is a space in the caret's ink, and it is on the
        // row — so the glyphs are read without it, and the caret is the subject
        // of the next test rather than of this one.
        let glyphs: String = drawn.chars().filter(|c| !c.is_whitespace()).collect();

        assert_eq!(
            glyphs,
            in_reading_order(DRAFT, true),
            "the draft is drawn right-to-left: {drawn:?}"
        );
        assert_eq!(
            glyphs.chars().next(),
            DRAFT.chars().last(),
            "and the glyph the reader reads last is the leftmost of the run: {drawn:?}"
        );
        // The bar's geometry is not the mode's: rows are broken logically, in
        // `wrap`, and a mode that moved a break would make the same draft a
        // different height on two terminals in the same window.
        assert_eq!(
            app.input.line.laid_out(78).rows,
            app.input.line.laid_out_in(78, BidiMode::Visual).rows,
            "the rows break the same way in both modes"
        );
    }

    /// The caret is at the cell of the draft it belongs to, not at the column it
    /// would have in the string.
    ///
    /// The caret one past the end of a right-to-left draft is owned by the piece
    /// that ends there, and that piece is drawn **first** — so the cell is the
    /// one the paint put it on, and [`crate::line::LaidOut::visual_column`] is
    /// the same number, which is what the emoji popup anchors itself on
    /// (STAGE-03).
    ///
    /// The default paints the same cell from the other side: under
    /// [`BidiMode::Terminal`] the row goes to the terminal as it is stored and the
    /// shaper reverses the run itself, so the caret goes on the last letter's cell,
    /// which is the leftmost of the run on screen.
    #[test]
    fn a_caret_in_a_right_to_left_draft_is_painted_at_the_cell_it_belongs_to() {
        let mut visual = App::mock().with_bidi(BidiMode::Visual);
        let mut terminal = App::mock();
        for app in [&mut visual, &mut terminal] {
            press(app, KeyCode::Char('i'));
            type_text(app, "שלום");
        }

        let visual_screen = screen(&visual, 80, 24);
        let visual_top = bar_top(&rows_of(&visual_screen)) as u16;
        let terminal_screen = screen(&terminal, 80, 24);
        let terminal_top = bar_top(&rows_of(&terminal_screen)) as u16;

        // The draft is drawn at column 1 of the bar, so its own columns are the
        // cells' x less one.
        assert_eq!(
            carets(&visual_screen, visual_top)[0].0,
            1 + u16::try_from(
                visual
                    .input
                    .line
                    .laid_out_in(78, BidiMode::Visual)
                    .visual_column
            )
            .expect("a column fits a u16"),
            "the painted caret is at the column the layout reports: {:?}",
            carets(&visual_screen, visual_top)
        );
        assert_eq!(
            carets(&terminal_screen, terminal_top)[0].0,
            // The terminal draws the run reversed, so the leftmost cell on screen is
            // the last letter's, and that is logical cell 0 for `שלום`.
            1,
            "and under the default the caret is on the last letter's cell"
        );
        assert_eq!(
            terminal.input.line.laid_out(78).visual_column,
            0,
            "and the layout names that same cell"
        );
    }

    /// An Arabic draft's caret sits on the cell of the last glyph drawn, under
    /// the default mode. Its column is `wrap::columns` over the text in front of
    /// it, and the glyphs are drawn one cluster to a cell, so the two must agree
    /// or the caret lands on the wrong letter.
    #[test]
    fn a_caret_after_an_arabic_draft_is_drawn_on_its_last_glyph() {
        let mut terminal = App::mock();
        press(&mut terminal, KeyCode::Char('i'));
        type_text(&mut terminal, "سلام");

        let buffer = screen(&terminal, 80, 24);
        let top = bar_top(&rows_of(&buffer)) as u16;
        let body = top + 1;
        let caret = carets(&buffer, top);
        assert_eq!(caret.len(), 1, "one caret on the draft: {caret:?}");
        let (caret_x, caret_y, _) = caret[0];
        assert_eq!(caret_y, body, "the caret is on the draft's row");

        // Four glyphs, one cell each, starting at the bar's first column.
        let glyphs: Vec<String> = (1..=4)
            .map(|x| buffer[(x, body)].symbol().to_owned())
            .collect();
        assert_eq!(
            glyphs,
            ["س", "ل", "ا", "م"],
            "the draft is drawn a glyph to a cell"
        );
        assert_eq!(
            caret_x,
            1,
            "the caret is on logical cell 0, which the terminal draws leftmost: {:?}",
            rows_of(&buffer)
        );
        assert_eq!(
            u16::try_from(terminal.input.line.laid_out(78).column).expect("a column fits a u16"),
            3,
            "the caret column is the whole string's width: the lam-alef pair is one column"
        );
    }

    /// The same draft under [`BidiMode::Visual`]: the glyphs are drawn in reverse,
    /// and the caret at the logical end of the draft is the cell in front of the
    /// first of them, which is the leftmost cell of the row.
    #[test]
    fn a_caret_after_an_arabic_draft_is_drawn_at_its_logical_end_in_visual_mode() {
        let mut visual = App::mock().with_bidi(BidiMode::Visual);
        press(&mut visual, KeyCode::Char('i'));
        type_text(&mut visual, "سلام");

        let buffer = screen(&visual, 80, 24);
        let top = bar_top(&rows_of(&buffer)) as u16;
        let body = top + 1;
        let caret = carets(&buffer, top);
        assert_eq!(caret.len(), 1, "one caret on the draft: {caret:?}");
        let (caret_x, caret_y, _) = caret[0];
        assert_eq!(caret_y, body, "the caret is on the draft's row");

        // The layout's own column for the caret, offset by the bar's border.
        let column = visual
            .input
            .line
            .laid_out_in(78, BidiMode::Visual)
            .visual_column;
        assert_eq!(
            caret_x,
            1 + u16::try_from(column).expect("a column fits a u16"),
            "the painted caret is at the column the layout reports"
        );
        let glyphs: String = (1..=4).map(|x| buffer[(x, body)].symbol()).collect();
        assert_eq!(glyphs, "مالس", "the four glyphs, drawn right to left");
        assert_eq!(
            buffer[(5, body)].symbol(),
            " ",
            "and the caret added no cell of its own after them"
        );
        // One past the end of a right-to-left row is the leftmost cell: the
        // run is left-aligned, so no cell lies further left. Column 0 of the
        // layout, cell 1 of the bar (the border is cell 0), on the `م`.
        assert_eq!(column, 0, "the end caret is the layout's leftmost column");
        assert_eq!(
            caret_x, 1,
            "which is the bar's first cell inside the border"
        );
        assert_eq!(buffer[(caret_x, body)].symbol(), "م");
    }

    /// `h` on a Visual right-to-left draft steps by painted cluster, so the
    /// caret's screen `x` falls, and `l` raises it again.
    #[test]
    fn h_and_l_move_a_visual_arabic_caret_across_the_painted_cells() {
        let mut app = App::mock().with_bidi(BidiMode::Visual);
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "سلام");
        press(&mut app, KeyCode::Esc);
        // The logical start is the rightmost cell, so there is room to go left.
        press(&mut app, KeyCode::Char('0'));

        let x = |app: &App| {
            let buffer = screen(app, 80, 24);
            let top = bar_top(&rows_of(&buffer)) as u16;
            carets(&buffer, top)[0].0
        };
        let start = x(&app);
        press(&mut app, KeyCode::Char('h'));
        let left = x(&app);
        assert!(left < start, "h moved the caret left: {start} -> {left}");
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(x(&app), start, "and l brought it back");
    }

    /// A prefix is counted in columns: a two-column string is two columns
    /// wide however many bytes it takes, so the lead never regresses to `len`.
    #[test]
    fn the_prompt_prefix_is_counted_in_columns_not_bytes() {
        assert_eq!(columns("中"), 2);
        assert_eq!("中".len(), 3);
    }

    /// While the line has the focus the bar draws a `·` for each space, and kitty
    /// does not end a right-to-left run at one: the whole row is a single run and
    /// the terminal reverses all of it. So under `Words` the focused bar hands
    /// the row over as stored, and the caret at the end sits on the last cell.
    #[test]
    fn a_focused_words_draft_is_emitted_as_stored_because_the_dot_joins_the_run() {
        let mut app = App::mock().with_bidi(BidiMode::Words);
        press(&mut app, KeyCode::Char('i'));
        type_text(&mut app, "سلام خوبی");

        let buffer = screen(&app, 80, 24);
        let top = bar_top(&rows_of(&buffer)) as u16;
        let body = top + 1;
        let cells = |from: u16, to: u16| -> String {
            (from..=to).map(|x| buffer[(x, body)].symbol()).collect()
        };

        assert_eq!(cells(1, 4), "سلام", "the first word stays first");
        assert_eq!(cells(5, 5), "·", "the space between them");
        assert_eq!(cells(6, 9), "خوبی", "and the second word stays last");
        assert_eq!(
            carets(&buffer, top)[0].0,
            1,
            "the end caret sits on the left edge of the reversed run"
        );
    }

    /// A draft nobody is typing in keeps its spaces, which end a run, so `Words`
    /// still emits its words in reverse order there.
    #[test]
    fn an_unfocused_words_draft_is_emitted_with_its_words_in_reverse_order() {
        let mut app = App::mock().with_bidi(BidiMode::Words);
        drafted(&mut app, "سلام خوبی");

        let buffer = screen(&app, 80, 24);
        let rows = rows_of(&buffer);
        let body = draft_top(&rows) as u16 + 1;
        let cells = |from: u16, to: u16| -> String {
            (from..=to).map(|x| buffer[(x, body)].symbol()).collect()
        };

        assert_eq!(cells(1, 4), "خوبی", "the second word comes first");
        assert_eq!(cells(6, 9), "سلام", "and the first word last");
    }

    /// A caret inside the first word of two, before the `ا` of `سلام` (typed
    /// around, since `Left` steps by painted column and not by character). The
    /// focused bar draws one right-to-left run, so its caret is mirrored onto
    /// the emitted cell that carries the letter: `ا` is drawn in cell 7 of nine.
    /// Checked on kitty 0.50.0 on macOS 27.0.1, 2026-11-17, with `make rtl-shots`
    /// (`draft_caret_mid`, `draft_caret_mid_words`).
    #[test]
    fn a_caret_inside_a_word_is_painted_on_the_cell_its_letter_is_drawn_in() {
        let caret_x = |mode: BidiMode| {
            let mut app = App::mock().with_bidi(mode);
            press(&mut app, KeyCode::Char('i'));
            type_text(&mut app, "ام خوبی");
            press(&mut app, KeyCode::Home);
            type_text(&mut app, "سل");
            let buffer = screen(&app, 80, 24);
            let top = bar_top(&rows_of(&buffer)) as u16;
            carets(&buffer, top)[0].0
        };

        assert_eq!(
            caret_x(BidiMode::Terminal),
            7,
            "the focused bar draws one right-to-left run"
        );
        assert_eq!(
            caret_x(BidiMode::Words),
            7,
            "the focused bar draws words as terminal"
        );
    }

    /// The selection's ink is mirrored like the caret's: kitty leaves the style
    /// on the emitted cell while the whole run reverses, so selecting `سلام`
    /// styles the cells that end up drawing `خوبی`.
    #[test]
    fn a_focused_selection_is_mirrored_onto_the_reversed_run() {
        let text = "سلام خوبی";
        let range = 0..text.len();
        assert_eq!(super::mirrored_selection(text, &range, &(0..8)), 9..17);
        assert_eq!(super::mirrored_selection(text, &range, &(9..17)), 0..8);
    }

    /// A half-space (ZWNJ, U+200C) is zero width: the terminal draws it on the cell
    /// of the letter in front, and it takes no cell of its own. So the Persian
    /// `می‌خواهم` is seven cells, with the ZWNJ riding on the `ی`, and no mode may
    /// give it a cell or move it onto another letter. What the gap looks like is
    /// the font's: ZWNJ stops the joining and a monospace cell has no half width.
    #[test]
    fn a_zwnj_rides_on_the_letter_before_it_and_takes_no_cell() {
        for mode in [BidiMode::Terminal, BidiMode::Words, BidiMode::Visual] {
            let mut app = App::mock().with_bidi(mode);
            press(&mut app, KeyCode::Char('i'));
            type_text(&mut app, "می\u{200c}خواهم");

            let buffer = screen(&app, 80, 24);
            let top = bar_top(&rows_of(&buffer)) as u16;
            let body = top + 1;
            let cells: Vec<&str> = (1..=7).map(|x| buffer[(x, body)].symbol()).collect();
            let all: String = cells.concat();

            assert!(
                all.contains("ی\u{200c}"),
                "{mode:?}: the ZWNJ stays on the cell of the letter before it: {cells:?}"
            );
            assert_eq!(
                cells.iter().filter(|c| c.contains('\u{200c}')).count(),
                1,
                "{mode:?}: and is on one cell only: {cells:?}"
            );
            assert_eq!(
                buffer[(8, body)].symbol().trim(),
                "",
                "{mode:?}: seven cells, none for the ZWNJ: {cells:?}"
            );
        }
    }

    /// A draft that reads left to right is the same row whichever mode draws it:
    /// the permutation is a no-op on left-to-right text, so the bar is not asked
    /// to do anything different and the default path is untouched.
    #[test]
    fn a_left_to_right_draft_is_drawn_alike_in_both_modes() {
        let mut visual = App::mock().with_bidi(BidiMode::Visual);
        let mut terminal = App::mock();
        for app in [&mut visual, &mut terminal] {
            press(app, KeyCode::Char('i'));
            type_text(app, "half a th");
        }

        let read = |buffer: &Buffer| {
            let top = bar_top(&rows_of(buffer)) as u16;
            bar_body(buffer, top + 1)
        };

        assert_eq!(
            read(&screen(&visual, 80, 24)),
            read(&screen(&terminal, 80, 24)),
            "one mode to draw it in"
        );
    }

    /// The glyphs of `text` as a right-to-left row draws them, left to right.
    ///
    /// The reverse of the string, for a fixture with no embedded left-to-right
    /// run — a property of these words rather than a claim about the algorithm,
    /// which [`crate::bidi`]'s own tests pin over the cases a reverse is not the
    /// answer to.
    fn in_reading_order(text: &str, visual: bool) -> String {
        if visual {
            text.chars().rev().collect()
        } else {
            text.to_owned()
        }
    }

    // ---- the caret --------------------------------------------------------

    /// `TestBackend` does not model a terminal cursor, so the cursor cannot be
    /// asserted here and has to be checked by hand. What can be asserted is that
    /// the bar asks for a position, and the arithmetic behind it is tested in
    /// `App` and in `crate::line`.
    #[test]
    fn a_long_draft_is_drawn_on_the_rows_the_caret_is_on() {
        let mut app = App::mock();
        press(&mut app, KeyCode::Char('i'));
        for line in 0..10 {
            if line > 0 {
                press_ctrl(&mut app, KeyCode::Char('j'));
            }
            type_text(&mut app, "a line of text");
        }

        let laid_out = app.input.line.laid_out(78);
        let first = laid_out.first_row(INPUT_MAX_ROWS);
        let drawn = flat(&screen(&app, 80, 24));

        assert_eq!(laid_out.rows.len(), 10);
        assert!(
            laid_out.row >= first && laid_out.row < first + INPUT_MAX_ROWS,
            "the caret is on screen: row {} of {first}..{}",
            laid_out.row,
            first + INPUT_MAX_ROWS
        );
        assert!(
            !drawn.contains("a line of text\na line of text"),
            "and the rows above it are not drawn under the bar: {drawn}"
        );
    }
}
