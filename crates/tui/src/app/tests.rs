use super::*;

use domain::message::{Reaction, ReactionCount, Translation};

#[test]
fn focus_report_defaults_to_undetected_and_not_focused() {
    assert_eq!(
        FocusReport::default(),
        FocusReport {
            reported: false,
            focused: true,
        }
    );
}

#[test]
fn a_key_after_a_reported_blur_proves_focus() {
    let mut unreported = FocusReport {
        reported: false,
        focused: false,
    };
    unreported.key_proves_focus();
    assert_eq!(
        unreported,
        FocusReport {
            reported: false,
            focused: false,
        }
    );

    let mut focused = FocusReport {
        reported: true,
        focused: true,
    };
    focused.key_proves_focus();
    assert_eq!(
        focused,
        FocusReport {
            reported: true,
            focused: true,
        }
    );

    let mut blurred = FocusReport {
        reported: true,
        focused: false,
    };
    blurred.key_proves_focus();
    assert_eq!(
        blurred,
        FocusReport {
            reported: true,
            focused: true,
        }
    );
}

/// A message in the sample conversation.
fn message(id: i64, text: &'static str) -> Message {
    Message {
        id,
        chat_id: MOCK_CHAT,
        text: Cow::Borrowed(text),
        timestamp: 1_730_000_000 + id,
        status: MessageStatus::Received,
        is_outgoing: false,
        reply_to: None,
        media: None,
        is_service: false,
        media_id: None,
    }
}

/// Messages of the sample conversation, with these identifiers.
fn page(ids: &[i64]) -> Vec<Message> {
    ids.iter().map(|id| message(*id, "text")).collect()
}

/// The same, however the identifiers are spelled.
fn numbered(ids: impl IntoIterator<Item = i64>) -> Vec<Message> {
    ids.into_iter().map(|id| message(id, "text")).collect()
}

/// `to` messages of a screenful each, which is a window of rows rather
/// than of lines.
fn tall_page(to: i64) -> Vec<Message> {
    (0..to)
        .map(|id| Message {
            text: Cow::Owned("x".repeat(400)),
            ..message(id, "text")
        })
        .collect()
}

/// A message in a conversation the sample data does not hold.
fn stranger(id: i64) -> Message {
    Message {
        chat_id: MOCK_CHAT + 1,
        ..message(id, "stranger")
    }
}

/// A message in a conversation the client holds nowhere at all.
fn unknown(id: i64) -> Message {
    Message {
        chat_id: 999,
        ..message(id, "unknown")
    }
}

/// How many unread messages the list holds for a conversation.
fn unread(app: &App, chat_id: i64) -> u32 {
    app.list
        .list
        .chats
        .iter()
        .find(|chat| chat.id == chat_id)
        .expect("the chat is in the list")
        .unread_count
}

/// The identifier of the message the cursor is on.
fn reading(app: &App) -> Option<i64> {
    app.conversation
        .conversation
        .window
        .get(app.conversation.vim.cursor())
        .map(|message| message.id)
}

/// The text the open conversation holds for a message.
fn text_of(app: &App, id: i64) -> Option<&str> {
    app.conversation
        .conversation
        .window
        .iter()
        .find(|message| message.id == id)
        .map(|message| message.text.as_ref())
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn press_ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(press(KeyCode::Char(ch)));
    }
}

/// The cursor to the top of what is loaded, which is where `gg` leaves it.
fn go_to_top(app: &mut App) {
    app.handle_key(press(KeyCode::Char('g')));
    app.handle_key(press(KeyCode::Char('g')));
}

/// The sample conversation, with `unread` messages waiting in it and its
/// newest message numbered `last`.
///
/// The sample conversation has nothing unread — it is the one the reader is
/// in — so the tests that are about where the unread messages start say how
/// many there are, and how the conversation is numbered.
fn with_unread(unread: u32, last: i64) -> App {
    let mut app = App::mock();
    let chat = app
        .list
        .list
        .chats
        .iter_mut()
        .find(|chat| chat.id == MOCK_CHAT)
        .expect("the sample conversation is in the list");
    chat.unread_count = unread;
    chat.last_message_id = Some(last);

    app
}

/// The sample conversation with its unread messages in front of what is
/// loaded: the conversation runs to 20, and the window stops at 8.
fn with_unread_out_of_reach(unread: u32) -> App {
    let mut app = with_unread(unread, 20);
    app.apply_latest(page(&[1, 2, 3, 4, 5, 6, 7, 8]));
    app
}

// ---- the frame -----------------------------------------------------

#[test]
fn a_new_application_holds_nothing_it_has_not_fetched() {
    let app = App::new();

    assert!(app.chats().is_empty());
    assert!(app.conversation.conversation.window.is_empty());
    assert_eq!(app.current_chat_id(), 0);
    assert!(!app.has_conversation());
    assert!(!app.wants_older(), "there is nothing to page through yet");
    assert!(!app.wants_newer());
}

#[test]
fn opening_a_chat_replaces_the_conversation_on_show() {
    let mut app = App::mock();
    app.select_chat(1);

    assert_eq!(app.list.selected_chat, 1);
    assert_eq!(app.current_chat_id(), 2);
    assert_eq!(
        app.conversation.conversation.window.chat_id, 2,
        "the window belongs to the chat that was opened"
    );
    assert!(
        app.conversation.conversation.window.is_empty(),
        "nothing has been fetched for it yet"
    );
    assert!(app.conversation.conversation.auto_follow());
    assert_eq!(app.conversation.vim.total(), 0);
}

/// The fetched list replaces whatever was there, and the reader's place
/// comes back inside it rather than pointing past the end of a shorter one.
#[test]
fn a_fetched_list_replaces_the_one_before_it() {
    let mut app = App::mock();
    app.select_chat(2);

    app.set_chats(mock_chats().into_iter().take(2).collect());

    assert_eq!(app.chats().len(), 2);
    assert_eq!(app.list.selected_chat, 1, "clamped into the shorter list");
    assert_eq!(app.current_chat_id(), 2);
}

/// A fetch that returns nobody leaves no conversation to be in: the window
/// belongs to a chat the list no longer holds.
#[test]
fn an_empty_fetch_closes_the_conversation() {
    let mut app = App::mock();

    app.set_chats(Vec::new());

    assert!(app.chats().is_empty());
    assert_eq!(app.current_chat_id(), 0);
    assert!(app.conversation.conversation.window.is_empty());
}

/// A refresh installs a new list around the reader's place, rather than
/// through the reset a chat switch runs: the conversation, the selection and
/// the draft stay, and the highlight follows the selected chat's id into a
/// list whose order has changed.
#[test]
fn a_refresh_keeps_the_conversation_selection_and_draft_purpose() {
    let mut app = App::mock();
    app.start_reply();
    let reply_to = app
        .conversation
        .reply_to
        .expect("the sample cursor is on a message");
    spanning(&mut app, 3, 5);
    app.list.selected_chat = 2;
    let highlighted = app.chats()[app.list.selected_chat].id;

    // The same conversations, reversed: an index would point at a different
    // one, so only restoring by id can keep the highlight where it was.
    let reversed: Vec<_> = app.chats().iter().rev().cloned().collect();
    let restored = app.refresh_chats(reversed);

    assert!(
        restored,
        "the open conversation is still in the fetched list"
    );
    assert_eq!(
        app.conversation.conversation.window.chat_id, MOCK_CHAT,
        "the conversation on show is untouched"
    );
    assert!(
        !app.conversation.conversation.window.is_empty(),
        "and so is its window"
    );
    assert_eq!(
        app.chats()[app.list.selected_chat].id,
        highlighted,
        "the highlight stays on the same chat while the reader browses"
    );
    assert_eq!(
        app.input.line.purpose(),
        PromptKind::Reply,
        "the draft is still a reply, not reset to a plain message"
    );
    assert_eq!(app.conversation.reply_to, Some(reply_to));
    assert_eq!(
        app.selection()
            .map(|selection| (selection.anchor.message_id, selection.focus.message_id)),
        Some((3, 5)),
        "the selection survives the list being replaced"
    );
}

/// Regression: every keystroke must be applied exactly once. Previously
/// the reader thread in `runtime.rs` dropped every other event, so typing
/// `s` then `q` produced only `q`.
#[test]
fn entering_insert_mode_then_typing_records_every_key() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    assert_eq!(app.ui.focus, Focus::Input);

    type_text(&mut app, "hello");
    assert_eq!(app.input.line.text(), "hello");
}

#[test]
fn escape_returns_to_the_line_and_then_to_the_conversation() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "hi");

    app.handle_key(press(KeyCode::Esc));

    assert_eq!(
        app.ui.focus,
        Focus::Input,
        "one escape stops typing, and the reader is still in the line"
    );
    assert_eq!(
        app.input.line.text(),
        "hi",
        "and the text is not thrown away"
    );
}

#[test]
fn backspace_removes_exactly_one_char_per_press() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "abc");
    app.handle_key(press(KeyCode::Backspace));

    assert_eq!(app.input.line.text(), "ab");
}

/// The headline behaviour, in the reader's words. Every Vim user presses
/// `Esc` to stop typing and look at the conversation, and losing four lines
/// to it with no warning was the most complaint-worthy thing this program
/// did.
#[test]
fn a_typed_message_survives_two_escapes() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "half a thought\nand the rest of it");

    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.ui.focus,
        Focus::Input,
        "the first escape stops typing: the reader is still in the line"
    );

    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "and the second looks away"
    );
    assert_eq!(
        app.input.line.text(),
        "half a thought\nand the rest of it",
        "with every word of it"
    );
}

/// A draft is per conversation: leaving one behind does not leak its words
/// into the next, which starts with whatever that conversation was left with,
/// and the reader's own conversation has its sentence back on return.
#[test]
fn a_draft_survives_a_conversation_switch() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "half a th");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));

    app.select_chat(1);

    assert!(
        app.input.line.is_empty(),
        "another conversation starts with its own draft, and has none"
    );

    app.select_chat(0);

    assert_eq!(
        app.input.line.text(),
        "half a th",
        "and the reader's own conversation has theirs again"
    );
}

/// A conversation nobody has typed in starts empty, rather than inheriting
/// the words of the one before it.
#[test]
fn another_conversation_starts_with_its_own_draft() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "half a th");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));

    app.select_chat(1);

    assert!(
        app.input.line.is_empty(),
        "the next conversation's own draft is nothing yet"
    );
}

/// Reply drafts retain their target across a conversation switch.
#[test]
fn a_reply_survives_a_conversation_switch() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('r')));
    let replied_to = app.conversation.reply_to.expect("reply target");
    type_text(&mut app, "sure");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));
    app.select_chat(1);
    app.select_chat(0);
    assert_eq!(app.input.line.text(), "sure");
    assert_eq!(app.input.line.purpose(), PromptKind::Reply);
    assert_eq!(app.conversation.reply_to, Some(replied_to));
    app.handle_key(press(KeyCode::Char('i')));
    assert_eq!(app.input.line.purpose(), PromptKind::Reply);
    assert_eq!(app.conversation.reply_to, Some(replied_to));
}

#[test]
fn an_edit_survives_a_conversation_switch() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    app.handle_key(press(KeyCode::Char('e')));
    let edited = app.conversation.editing.expect("edit target");
    type_text(&mut app, " changed");
    let text = app.input.line.text().to_owned();
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));
    app.select_chat(1);
    app.select_chat(0);
    assert_eq!(app.input.line.text(), text);
    assert_eq!(app.input.line.purpose(), PromptKind::Edit);
    assert_eq!(app.conversation.editing, Some(edited));
    assert_eq!(app.conversation.reply_to, None);
    app.handle_key(press(KeyCode::Char('i')));
    assert_eq!(app.input.line.text(), text);
    assert_eq!(app.input.line.purpose(), PromptKind::Edit);
}

/// The rule for what a draft is: the bar is always a draft, so switching away
/// from it and coming back finds the text rather than a blank field.
#[test]
fn a_draft_is_still_there_after_a_submit_that_sent_it() {
    let mut app = App::mock();
    submit(&mut app, "ping");

    assert!(
        app.input.line.is_empty(),
        "a sent message leaves nothing behind, or `Enter` would send it twice"
    );

    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "next");

    assert_eq!(
        app.input.line.text(),
        "next",
        "and the next one starts clean"
    );
}

/// Types `text` and submits it, leaving a queued placeholder.
fn submit(app: &mut App, text: &str) {
    app.handle_key(press(KeyCode::Char('i')));
    type_text(app, text);
    app.handle_key(press(KeyCode::Enter));
}

#[test]
fn enter_shows_the_typed_message_while_it_is_on_its_way() {
    let mut app = App::mock();
    let before = app.conversation.conversation.window.len();

    submit(&mut app, "ping");

    assert_eq!(app.conversation.conversation.window.len(), before + 1);
    let id = app.next_queued_send().expect("the send is queued").temp_id;
    assert_eq!(id, -1, "the first placeholder is minus one");
    assert_eq!(text_of(&app, id), Some("ping"));
    assert_eq!(
        reading(&app),
        Some(id),
        "a message just typed is the one on screen"
    );
    assert_eq!(app.ui.mode, Mode::Normal);

    assert_eq!(
        app.next_queued_send(),
        Some(crate::OutboxSend {
            chat_id: MOCK_CHAT,
            temp_id: id,
            text: "ping".to_owned(),
            reply_to: None,
            failure: None,
            sending: false,
        })
    );
    assert_eq!(
        app.take_action(),
        None,
        "text sends bypass the action queue"
    );
    assert!(!app.is_sending(), "the driver starts a queued send");
}

#[test]
fn typing_with_no_conversation_open_composes_nothing() {
    let mut app = App::new();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "ping");
    app.handle_key(press(KeyCode::Enter));

    assert!(app.conversation.conversation.window.is_empty());
}

#[test]
fn a_second_send_is_queued_while_one_is_on_its_way() {
    let mut app = App::mock();
    submit(&mut app, "first");
    let first = app.next_queued_send().expect("the first send is queued");
    app.mark_send_sending(first.chat_id, first.temp_id);
    app.begin_send(first.temp_id);
    let before = app.conversation.conversation.window.len();

    submit(&mut app, "second");

    assert_eq!(
        app.conversation.conversation.window.len(),
        before + 1,
        "both messages keep their placeholders until the sender settles them"
    );
    assert_eq!(
        app.next_queued_send().expect("the next send").text,
        "second"
    );
    assert_eq!(app.conversation.sending, Some(first.temp_id));
    assert_eq!(app.snapshot_sends().len(), 2);
    assert_eq!(app.take_action(), None);
}

/// Two requests made between two ticks are two requests. A single slot
/// would let the second replace the first, and the first would never be
/// sent — the bug this queue exists to prevent.
#[test]
fn two_actions_queued_together_are_taken_in_order() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9), "an outgoing message");

    // First edit.
    app.handle_key(press(KeyCode::Char('e')));
    type_text(&mut app, " one");
    app.handle_key(press(KeyCode::Enter));
    // Second edit, before the caller has taken the first.
    app.handle_key(press(KeyCode::Char('e')));
    type_text(&mut app, " two");
    app.handle_key(press(KeyCode::Enter));

    let first = app.take_action().expect("the first edit is queued");
    let second = app.take_action().expect("the second edit is queued");

    assert!(
        first != second,
        "the two edits must be distinct operations, not one twice"
    );
    assert_eq!(app.take_action(), None, "and the queue is drained");
}

#[test]
fn a_queued_forward_is_taken_with_its_fields_in_order() {
    let mut app = App::mock();
    app.outbox.actions.push_back(Action::Forward {
        chat_id: 1,
        message_ids: vec![10, 11],
        dest_chat_id: 2,
    });

    assert_eq!(
        app.take_action(),
        Some(Action::Forward {
            chat_id: 1,
            message_ids: vec![10, 11],
            dest_chat_id: 2,
        }),
    );
    assert_eq!(app.take_action(), None, "and the queue is drained");
}

// ---- focus and the panes --------------------------------------------

/// The sample data, with the focus on the chat list.
fn on_the_chat_list() -> App {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('h')));
    app
}

#[test]
fn a_new_application_has_the_conversation_focused() {
    assert_eq!(App::new().ui.focus, Focus::Conversation);
}

#[test]
fn h_leaves_the_conversation_for_the_chat_list_and_l_comes_back() {
    let mut app = App::mock();
    assert_eq!(app.ui.focus, Focus::Conversation);

    app.handle_key(press(KeyCode::Char('h')));
    assert_eq!(app.ui.focus, Focus::ChatList);

    // The conversation's own motions are not the list's: `k` up there moved
    // the cursor, and here it moves the highlight.
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(app.list.selected_chat, 0);
    assert_eq!(reading(&app), Some(10), "the cursor did not move");

    app.handle_key(press(KeyCode::Char('l')));
    assert_eq!(app.ui.focus, Focus::Conversation);
}

#[test]
fn tab_walks_the_panes_in_the_order_they_are_drawn_and_wraps() {
    let mut app = App::mock();

    let mut seen = vec![app.ui.focus];
    for _ in 0..3 {
        app.handle_key(press(KeyCode::Tab));
        seen.push(app.ui.focus);
    }

    assert_eq!(
        seen,
        vec![
            Focus::Conversation,
            Focus::Input,
            Focus::ChatList,
            Focus::Conversation
        ],
        "one full turn of Tab is back where it started"
    );
}

#[test]
fn backtab_walks_the_other_way() {
    let mut app = App::mock();

    app.handle_key(press(KeyCode::BackTab));
    assert_eq!(app.ui.focus, Focus::ChatList);

    app.handle_key(press(KeyCode::BackTab));
    assert_eq!(app.ui.focus, Focus::Input);
}

/// `Esc` abandons the line and `Ctrl+w` only looks away from it, because a
/// reader stepping between panes should not lose a half-written sentence.
#[test]
fn ctrl_w_leaves_the_line_keeping_what_was_typed() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "half a th");

    app.handle_key(press_ctrl('w'));

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(
        app.input.line.text(),
        "half a th",
        "the line is not thrown away"
    );

    // And it is still there to come back to, rather than lost.
    app.handle_key(press(KeyCode::Tab));
    assert_eq!(app.input.line.text(), "half a th");
}

#[test]
fn ctrl_w_outside_the_line_does_nothing() {
    let mut app = App::mock();

    app.handle_key(press_ctrl('w'));

    assert_eq!(app.ui.focus, Focus::Conversation);
}

/// A selection belongs to the conversation, so a pane that is not the
/// conversation cannot be entered over the top of one.
#[test]
fn leaving_the_conversation_drops_a_visual_selection() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('v')));
    assert_eq!(app.ui.mode, Mode::Visual);

    app.handle_key(press(KeyCode::Tab));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.ui.mode, Mode::Normal);
}

#[test]
fn the_chat_list_highlight_moves_and_stops_at_both_ends() {
    let mut app = on_the_chat_list();

    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(app.list.selected_chat, 1);
    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(app.list.selected_chat, 2);
    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(app.list.selected_chat, 2, "and clamps at the end");

    app.handle_key(press(KeyCode::Char('k')));
    app.handle_key(press(KeyCode::Char('k')));
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(app.list.selected_chat, 0, "and at the start");
}

/// A moment long enough after any keystroke this test could have pressed for
/// the highlight to have settled.
fn settled() -> Instant {
    Instant::now() + CHAT_SWITCH_DELAY
}

/// Moving the highlight asks for the conversation it names, but not before
/// the reader has stopped: a held `j` would otherwise fetch every chat it
/// scrolled past.
#[test]
fn a_moving_highlight_waits_for_the_reader_to_stop() {
    let mut app = on_the_chat_list();

    app.handle_key(press(KeyCode::Char('j')));
    assert!(
        app.take_pending_chat(Instant::now()).is_none(),
        "nothing is asked for while the key is still moving"
    );

    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(
        app.list.selected_chat, 2,
        "the highlight follows the key at once"
    );

    assert_eq!(
        app.take_pending_chat(settled()),
        Some(2),
        "and the conversation it landed on is asked for once it settles"
    );
    assert_eq!(
        app.take_pending_chat(settled()),
        None,
        "taken once, like every other hand-over"
    );
}

#[test]
fn a_debounce_elapsed_but_the_highlight_moving_again_defers_the_open() {
    let mut app = on_the_chat_list();

    app.handle_key(press(KeyCode::Char('j')));
    let settled = settled();
    assert_eq!(app.take_pending_chat(settled), Some(1));

    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(
        app.take_pending_chat(settled),
        None,
        "the second press restarts the wait rather than slipping through it"
    );
}

#[test]
fn gg_and_g_reach_both_ends_of_the_chat_list() {
    let mut app = on_the_chat_list();

    app.handle_key(press(KeyCode::Char('G')));
    assert_eq!(app.list.selected_chat, 2);
    assert_eq!(app.take_pending_chat(settled()), Some(2));

    app.handle_key(press(KeyCode::Char('g')));
    app.handle_key(press(KeyCode::Char('g')));
    assert_eq!(app.list.selected_chat, 0);
    assert_eq!(app.take_pending_chat(settled()), Some(0));
}

/// A lone `g` is a key with no meaning of its own, so it must not still be
/// waiting to be the first half of a `gg` several keys later.
#[test]
fn a_lone_g_does_not_wait_to_be_the_first_half_of_gg() {
    let mut app = on_the_chat_list();

    app.handle_key(press(KeyCode::Char('G')));
    app.handle_key(press(KeyCode::Char('g')));
    app.handle_key(press(KeyCode::Char('x')));
    app.handle_key(press(KeyCode::Char('g')));
    assert_eq!(
        app.list.selected_chat, 2,
        "the `g` after the `x` starts a sequence rather than finishing one"
    );

    app.handle_key(press(KeyCode::Char('g')));
    assert_eq!(app.list.selected_chat, 0);
}

/// `Enter` is a reader saying "this one", not a movement, so it shows the
/// card at once and takes the focus to the card's pane.
#[test]
fn enter_in_the_chat_list_shows_its_card_at_once() {
    let mut app = on_the_chat_list();
    app.handle_key(press(KeyCode::Char('j')));
    let shown = app.conversation.conversation.window.chat_id;

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.ui.pane, Pane::Profile(ProfileId::User(2)));
    assert_eq!(app.list.selected_chat, 1);
    assert_eq!(
        app.conversation.conversation.window.chat_id, shown,
        "the conversation window is not replaced by the card"
    );
    assert_eq!(
        app.take_pending_chat(settled()),
        None,
        "and there is nothing left to open afterwards"
    );
}

/// The highlight settling shows the card for the chat it landed on, and only
/// the card: the conversation is neither opened nor replaced, and the focus
/// stays on the list so `j` and `k` keep browsing.
#[test]
fn a_settled_highlight_shows_the_card_not_the_conversation() {
    let mut app = on_the_chat_list();
    let shown = app.conversation.conversation.window.chat_id;
    assert_ne!(
        shown, 2,
        "the conversation on show is not the one browsed to"
    );

    app.handle_key(press(KeyCode::Char('j')));
    assert_ne!(
        app.ui.pane,
        Pane::Profile(ProfileId::User(2)),
        "the card waits for the reader to stop"
    );

    assert!(app.open_settled_card(settled()));

    assert_eq!(app.ui.pane, Pane::Profile(ProfileId::User(2)));
    assert_eq!(
        app.conversation.conversation.window.chat_id, shown,
        "the conversation window was not replaced"
    );
    assert_eq!(app.ui.focus, Focus::ChatList);

    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(
        app.list.selected_chat, 2,
        "the list still moves under the card"
    );
}

/// Enter on the card is the confirm: the chat it is about is opened as choosing
/// it from the list would open it, and the card is put away.
#[test]
fn enter_on_the_card_opens_its_conversation() {
    let mut app = on_the_chat_list();
    app.handle_key(press(KeyCode::Char('j')));
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(app.ui.pane, Pane::Profile(ProfileId::User(2)));
    assert_ne!(
        app.conversation.conversation.window.chat_id, 2,
        "the card alone does not open the conversation"
    );

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.conversation.conversation.window.chat_id, 2);
    assert_eq!(app.ui.pane, Pane::Conversation);
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.list.selected_chat, 1);
}

#[test]
fn confirming_the_open_chat_keeps_its_messages_draft_and_fetch() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "unfinished draft");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));
    let before: Vec<_> = app
        .conversation
        .conversation
        .window
        .iter()
        .map(|message| message.id)
        .collect();
    app.begin_fetch(FetchDirection::Latest);
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(app.ui.pane, Pane::Profile(ProfileId::User(MOCK_CHAT)));
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(app.ui.pane, Pane::Conversation);
    assert_eq!(
        app.conversation
            .conversation
            .window
            .iter()
            .map(|message| message.id)
            .collect::<Vec<_>>(),
        before
    );
    assert_eq!(app.input.line.text(), "unfinished draft");
    assert!(app.is_fetching(FetchDirection::Latest));
}

#[test]
fn chat_command_for_open_chat_keeps_its_messages() {
    let mut app = App::mock();
    let before: Vec<_> = app
        .conversation
        .conversation
        .window
        .iter()
        .map(|message| message.id)
        .collect();
    run_command_line(&mut app, "chat 1");
    assert_eq!(
        app.conversation
            .conversation
            .window
            .iter()
            .map(|message| message.id)
            .collect::<Vec<_>>(),
        before
    );
}

/// A card whose chat the list does not hold: Enter lists the private chat and
/// opens it, as `open_user` does for a new conversation. The card is put away
/// and the conversation is on show with the focus on it.
#[test]
fn enter_on_a_card_for_an_unlisted_chat_lists_and_opens_it() {
    const UNLISTED: i64 = 987_654;
    let mut app = on_the_chat_list();
    assert!(
        app.list.list.chats.iter().all(|chat| chat.id != UNLISTED),
        "the set-up is an id the list does not hold"
    );
    // What `open_card` leaves behind: the card on show, the focus on it.
    app.ui.set_pane(Pane::Profile(ProfileId::User(UNLISTED)));
    app.ui.set_focus(Focus::Conversation);

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.conversation.conversation.window.chat_id, UNLISTED);
    assert_eq!(app.ui.pane, Pane::Conversation);
    assert_eq!(app.ui.focus, Focus::Conversation);
    let listed = app
        .list
        .list
        .chats
        .iter()
        .position(|chat| chat.id == UNLISTED)
        .expect("the chat is now in the list");
    assert_eq!(
        app.list.list.chats[listed].kind,
        domain::chat::ChatKind::Private
    );
    assert_eq!(
        app.list.list.chats[listed].title,
        UNLISTED.to_string(),
        "no card name was read, so the peer id is the title"
    );
    assert_eq!(app.list.selected_chat, listed);
}

/// A movement in one pane must not answer for the other: the sample
/// conversation's `k` walks messages, and the list's walks conversations.
#[test]
fn a_pane_only_answers_for_itself() {
    let mut app = on_the_chat_list();

    app.handle_key(press(KeyCode::Char('g')));
    assert_eq!(
        app.list.selected_chat, 0,
        "`gg` in the list, not the top of a window"
    );
    assert_eq!(app.conversation.conversation.window.chat_id, MOCK_CHAT);
}

// ---- a selection the window can move under -------------------------

/// A selection spanning two whole messages, made directly.
///
/// The keys that make one are bound in a later step, and the question this
/// section is about is what survives the window moving rather than how a
/// selection was made — so it is built here rather than pressed.
fn spanning(app: &mut App, anchor: i64, focus: i64) {
    app.conversation.selection = Some(Selection {
        anchor: Mark::whole(anchor),
        focus: Mark::whole(focus),
    });
}

/// The invariant a selection is most likely to break: a page landing under a
/// live one shifts every index in the window, so restoring the cursor alone
/// would leave the selection covering different messages — and the next `d`
/// would delete something the reader did not select.
#[test]
fn a_page_landing_under_a_selection_keeps_both_of_its_ends() {
    let mut app = App::mock();
    app.apply_latest(numbered(10..=20));
    spanning(&mut app, 11, 15);

    assert!(app.apply_older(numbered(1..=9)));

    let selection = app.selection().expect("both messages are still loaded");
    assert_eq!(
        (selection.anchor.message_id, selection.focus.message_id),
        (11, 15),
        "the ends are identifiers, so the nine that went in front of them cannot move them"
    );
    assert_eq!(
        app.covered(app.selection()),
        10..15,
        "and it still covers exactly what it did"
    );
}

/// The same, from the other end: an arrival pushes the oldest messages out of
/// a window that is at its cap.
#[test]
fn an_arrival_that_pushes_an_end_out_of_the_window_drops_the_selection() {
    let cap = i64::try_from(CONVERSATION_WINDOW).expect("the cap fits an identifier");
    let mut app = App::mock();
    app.apply_latest(numbered(1..=cap));
    spanning(&mut app, 1, 3);

    assert!(app.apply_newer(numbered(cap + 1..=cap + 2)));
    assert!(
        app.conversation
            .conversation
            .window
            .position_of(1)
            .is_none(),
        "the oldest message has been pushed out of a window at its cap"
    );

    assert_eq!(
        app.selection(),
        None,
        "half a selection is worse than none: `d` on it would be a one-message \
         deletion the reader did not ask for"
    );
}

#[test]
fn a_window_that_is_replaced_takes_the_selection_with_it() {
    let mut app = App::mock();
    spanning(&mut app, 2, 4);

    app.apply_latest(numbered(1..=10));

    assert_eq!(
        app.selection(),
        None,
        "a page that replaces the window has moved every message in it"
    );
}

#[test]
fn a_jump_replaces_the_window_and_the_selection_with_it() {
    let mut app = with_unread(2, 20);
    go_to_top(&mut app);
    let jump = app.pending_jump().expect("the target is not loaded");
    spanning(&mut app, 1, 2);

    assert!(app.apply_jump(&numbered(1..=8), jump.target_id));

    assert_eq!(app.selection(), None);
}

#[test]
fn opening_another_conversation_takes_the_selection_with_it() {
    let mut app = App::mock();
    spanning(&mut app, 2, 4);

    app.select_chat(1);

    assert_eq!(app.selection(), None);
}

/// A mark on a message the window does not hold is a mark nothing can draw
/// and `d` cannot act on, so it is refused rather than recorded.
#[test]
fn a_selection_can_only_be_started_on_a_message_that_is_loaded() {
    let mut app = App::mock();

    assert!(app.select(4, Some(0)));
    assert_eq!(
        app.selection().and_then(Selection::text_range),
        Some((4, 0..0)),
        "and it starts collapsed, which is what `v` leaves behind"
    );

    assert!(!app.select(999, Some(0)));
    assert_eq!(
        app.selection().and_then(Selection::text_range),
        Some((4, 0..0)),
        "and a refused mark leaves the selection that was there"
    );
}

// ---- the motions ----------------------------------------------------

/// The characters of the message under the cursor, for a motion's answer.
fn selected_chars(app: &App) -> Option<(i64, Range<usize>)> {
    app.selection().and_then(Selection::text_range)
}

/// The messages the selection covers, oldest first.
fn selected_messages(app: &App) -> Vec<i64> {
    let covered = app.covered(app.selection());

    app.conversation
        .conversation
        .window
        .iter()
        .skip(covered.start)
        .take(covered.len())
        .map(|message| message.id)
        .collect()
}

/// The focus, as a message and a character position.
fn focused(app: &App) -> Option<(i64, Option<usize>)> {
    app.selection()
        .map(|selection| (selection.focus.message_id, selection.focus.char))
}

fn key(app: &mut App, c: char) {
    app.handle_key(press(KeyCode::Char(c)));
}

#[test]
fn v_starts_a_charwise_selection_at_the_first_character() {
    let mut app = App::mock();
    go_to_top(&mut app);

    key(&mut app, 'v');

    assert_eq!(app.ui.mode, Mode::Visual);
    assert_eq!(
        selected_chars(&app),
        Some((1, 0..0)),
        "a position, which is a span of no characters yet"
    );
}

#[test]
fn v_then_l_selects_one_character() {
    let mut app = App::mock();
    go_to_top(&mut app);

    key(&mut app, 'v');
    key(&mut app, 'l');

    assert_eq!(selected_chars(&app), Some((1, 0..1)));
}

/// `h` and `Left` go to the cluster painted on the left, `l` and `Right` to the
/// one on the right, and on a right-to-left message that is the reverse of the
/// logical step.
#[test]
fn visual_h_and_l_follow_the_painted_column_on_an_rtl_message() {
    let mut app = App::mock().with_bidi(BidiMode::Visual);
    app.conversation
        .conversation
        .window
        .replace(vec![message(1, "שלום")]);
    app.conversation.vim.set_total(1);
    app.conversation.vim.set_cursor(0);
    let focus = |app: &App| app.selection().and_then(|s| s.focus.char);

    key(&mut app, 'v');
    assert_eq!(
        focus(&app),
        Some(0),
        "the first letter is painted rightmost"
    );

    key(&mut app, 'l');
    assert_eq!(focus(&app), Some(0), "nothing lies right of it");
    key(&mut app, 'h');
    assert_eq!(focus(&app), Some(1));
    app.handle_key(press(KeyCode::Left));
    assert_eq!(focus(&app), Some(2));
    app.handle_key(press(KeyCode::Right));
    assert_eq!(focus(&app), Some(1));
}

#[test]
fn v_then_j_selects_two_messages() {
    let mut app = App::mock();
    go_to_top(&mut app);

    key(&mut app, 'v');
    key(&mut app, 'j');

    assert_eq!(
        selected_messages(&app),
        vec![1, 2],
        "two ends in two messages are a set of messages"
    );
    assert_eq!(selected_chars(&app), None);
    assert_eq!(reading(&app), Some(2), "and the cursor followed the focus");
}

/// The first sample message, whose words are `Hey,` `is` `the` `build`
/// `green?`.
const SAMPLE: &str = "Hey, is the build green?";

/// A selection dropped and Normal restored, the way a reader leaves one.
fn escape(app: &mut App) {
    app.handle_key(press(KeyCode::Esc));
}

#[test]
fn v_then_selecting_upward_covers_the_same_messages() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'j');
    key(&mut app, 'j');

    key(&mut app, 'V');
    assert_eq!(selected_messages(&app), vec![3]);
    key(&mut app, 'k');
    key(&mut app, 'k');

    assert_eq!(
        selected_messages(&app),
        vec![1, 2, 3],
        "a selection dragged upwards covers the same messages as one dragged down"
    );
}

#[test]
fn capital_v_selects_a_whole_message() {
    let mut app = App::mock();
    go_to_top(&mut app);

    key(&mut app, 'V');

    assert_eq!(selected_messages(&app), vec![1]);
    assert_eq!(
        focused(&app),
        Some((1, None)),
        "and there is no place inside it"
    );
}

/// A linewise selection has nowhere inside it to move, so the character
/// motions do nothing — which is what Vim does, and what the status line's
/// count already tells the reader.
#[test]
fn a_character_motion_over_a_whole_message_does_nothing() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'V');

    for motion in ['h', 'l', 'w', 'b', 'e', '0', '$'] {
        key(&mut app, motion);
        assert_eq!(focused(&app), Some((1, None)), "after {motion}");
    }

    assert_eq!(
        selected_messages(&app),
        vec![1],
        "and the selection is intact"
    );
}

#[test]
fn o_swaps_the_ends_without_changing_the_selection() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');
    for _ in 0..3 {
        key(&mut app, 'l');
    }
    let before = selected_chars(&app);
    let anchor = app.selection().expect("held").anchor;
    let focus = focused(&app).expect("held");

    key(&mut app, 'o');

    assert_eq!(selected_chars(&app), before, "only the direction changed");
    assert_eq!(focused(&app), Some((anchor.message_id, anchor.char)));
    assert_eq!(app.selection().expect("held").focus.message_id, focus.0);

    key(&mut app, 'o');
    assert_eq!(focused(&app), Some(focus), "and twice is the original");
}

#[test]
fn escape_drops_the_selection_and_returns_to_normal() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');
    key(&mut app, 'j');

    escape(&mut app);

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.selection(), None);
}

#[test]
fn a_selection_does_not_outlive_the_status_that_announced_it() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');
    let selected = app.status_text();
    assert!(
        selected.contains("selected"),
        "a selection says so: {selected:?}"
    );

    escape(&mut app);

    assert!(
        !app.status_text().contains("selected"),
        "so the status line does not keep describing a selection that is gone: {:?}",
        app.status_text()
    );
}

#[test]
fn the_word_motions_walk_the_words_of_a_message() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');

    key(&mut app, 'w');
    assert_eq!(focused(&app), Some((1, Some(5))), "over `is`");
    key(&mut app, 'w');
    assert_eq!(focused(&app), Some((1, Some(8))), "and over `the`");
    key(&mut app, 'e');
    assert_eq!(
        focused(&app),
        Some((1, Some(10))),
        "and `e` to the end of it"
    );
    key(&mut app, 'b');
    assert_eq!(
        focused(&app),
        Some((1, Some(8))),
        "and `b` back to its start"
    );
}

#[test]
fn zero_and_the_end_are_the_ends_of_the_message() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');

    key(&mut app, '$');
    let last = SAMPLE.chars().count() - 1;
    assert_eq!(focused(&app), Some((1, Some(last))));

    key(&mut app, '0');
    assert_eq!(focused(&app), Some((1, Some(0))));
}

#[test]
fn f_and_t_find_a_character_in_the_message() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');

    key(&mut app, 'f');
    key(&mut app, 'i');
    assert_eq!(
        focused(&app),
        Some((1, Some(5))),
        "`fi` lands on the `i` of `is`"
    );

    key(&mut app, 'f');
    key(&mut app, 'i');
    assert_eq!(focused(&app), Some((1, Some(14))), "and the next one");

    key(&mut app, 'F');
    key(&mut app, 'i');
    assert_eq!(focused(&app), Some((1, Some(5))), "`Fi` goes back");
}

/// The key after `f` is the character to look for, whatever it is — that is
/// what `fw` means. A `w` there is a letter to find, not a motion, and this
/// message has no `w` in it.
#[test]
fn the_key_after_f_is_the_character_and_not_another_motion() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');

    key(&mut app, 'f');
    key(&mut app, 'w');

    assert_eq!(
        focused(&app),
        Some((1, Some(0))),
        "nothing was found, so nothing moved — and `w` was not a motion"
    );
}

/// A `f` whose character has not been typed must not still be waiting when an
/// unrelated key arrives, or that key would be read as the character.
#[test]
fn a_find_waiting_for_its_character_is_forgotten_by_another_key() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');

    key(&mut app, 'f');
    app.handle_key(press(KeyCode::Enter));
    key(&mut app, 'l');

    assert_eq!(
        focused(&app),
        Some((1, Some(1))),
        "the `l` was a motion, so the `f` was not half of one"
    );
}

/// A message's own text is the boundary, whatever the motion: crossing into
/// the next message is `j`'s job, and a motion that did it silently would
/// change what the reader thinks they selected.
#[test]
fn a_character_motion_never_leaves_the_message() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');
    let last = SAMPLE.chars().count() - 1;

    for motion in ['w', 'e', '$', 'b'] {
        for _ in 0..40 {
            key(&mut app, motion);
        }

        let (id, at) = focused(&app).expect("still a selection");
        assert_eq!(id, 1, "{motion} stayed on the message it started on");
        assert!(at.is_some_and(|at| at <= last), "{motion} landed on {at:?}");
    }

    // Where each of them does end up, so the test above is not satisfied by a
    // motion that simply does nothing.
    for (motion, bound) in [('b', 0), ('e', last), ('$', last), ('w', 18)] {
        let mut app = App::mock();
        go_to_top(&mut app);
        key(&mut app, 'v');
        for _ in 0..40 {
            key(&mut app, motion);
        }
        assert_eq!(focused(&app), Some((1, Some(bound))), "{motion}");
    }
}

#[test]
fn a_character_motion_moves_over_a_multibyte_character_rather_than_inside_it() {
    let mut app = App::mock();
    app.apply_latest(vec![Message {
        text: Cow::Borrowed("é😀x"),
        ..message(1, "unused")
    }]);
    go_to_top(&mut app);
    key(&mut app, 'v');

    key(&mut app, 'l');
    assert_eq!(
        focused(&app),
        Some((1, Some(1))),
        "over the two-byte character"
    );
    key(&mut app, 'l');
    assert_eq!(focused(&app), Some((1, Some(2))), "and the four-byte one");
    key(&mut app, 'l');
    assert_eq!(focused(&app), Some((1, Some(2))), "and stops at the last");
    key(&mut app, 'h');
    assert_eq!(focused(&app), Some((1, Some(1))));
}

/// The character position rides along to the next message, clamped, so that a
/// selection which has been moved within a message keeps its relative place.
#[test]
fn a_character_position_carries_to_the_next_message_and_clamps() {
    let mut app = App::mock();
    app.apply_latest(vec![message(1, "a long first message"), message(2, "hi")]);
    go_to_top(&mut app);
    key(&mut app, 'v');
    for _ in 0..10 {
        key(&mut app, 'l');
    }
    assert_eq!(focused(&app), Some((1, Some(10))));

    key(&mut app, 'j');

    assert_eq!(
        focused(&app),
        Some((2, Some(1))),
        "clamped to the end of a two-character message"
    );
}

/// Leaving the pane drops a selection, because a selection for a conversation
/// nobody is looking at would leave `d` holding something invisible.
#[test]
fn leaving_the_conversation_drops_the_selection() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');
    key(&mut app, 'j');

    app.handle_key(press(KeyCode::Tab));

    assert_eq!(app.selection(), None);
    assert_eq!(app.ui.mode, Mode::Normal);
}

// ---- yanking and pasting --------------------------------------------

/// The sample conversation, at the top, with the first message selected.
fn selecting_message_one(charwise: bool) -> App {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, if charwise { 'v' } else { 'V' });
    app
}

/// What the register holds.
fn yanked(app: &App) -> Vec<String> {
    app.register().lines().to_vec()
}

#[test]
fn y_pulls_a_text_selection_into_the_register_and_ends_the_selection() {
    let mut app = selecting_message_one(true);
    for _ in 0..8 {
        key(&mut app, 'l');
    }

    key(&mut app, 'y');

    assert_eq!(yanked(&app), vec!["Hey, is ".to_owned()]);
    assert_eq!(
        app.ui.mode,
        Mode::Normal,
        "a yank ends the selection, as in Vim"
    );
    assert_eq!(app.selection(), None);
}

#[test]
fn y_pulls_one_line_per_message_oldest_first() {
    let mut app = selecting_message_one(false);
    key(&mut app, 'j');
    key(&mut app, 'j');

    key(&mut app, 'y');

    assert_eq!(
        yanked(&app),
        vec![
            "Hey, is the build green?".to_owned(),
            "Yes — clippy is happy.".to_owned(),
            "Nice. Did you pin the toolchain?".to_owned(),
        ],
        "three messages, oldest first, whatever order they were selected in"
    );
}

/// A yank with no motion behind it is a position, not a span, and there is
/// nothing in it to take. Said rather than silently emptying the register.
#[test]
fn a_selection_that_covers_nothing_says_so_rather_than_yanking_nothing() {
    let mut app = selecting_message_one(true);

    key(&mut app, 'y');

    assert!(
        app.ui.status.contains("nothing to yank"),
        "got {:?}",
        app.ui.status
    );
    assert_eq!(
        app.status_text(),
        app.ui.status,
        "and the refusal is on the screen: a selection's own note outranks a \
         transient status, so leaving Visual is what makes it visible at all"
    );
    assert!(yanked(&app).is_empty());
    assert_eq!(app.ui.mode, Mode::Normal);
}

/// A yank with no paste is a one-way trip to the system clipboard, which is
/// not somewhere a message can be sent from.
#[test]
fn p_opens_the_line_with_what_was_yanked() {
    let mut app = selecting_message_one(false);
    key(&mut app, 'j');
    key(&mut app, 'y');

    key(&mut app, 'p');

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::Message);
    assert_eq!(
        app.input.line.text(),
        "Hey, is the build green?\nYes — clippy is happy.",
        "two messages, pasted as two lines"
    );
}

/// The register holds owned text, so a page landing between the yank and the
/// paste cannot pull the text out from under it.
#[test]
fn what_was_yanked_survives_a_page_landing() {
    let mut app = App::mock();
    app.apply_latest(numbered(10..=20));
    go_to_top(&mut app);
    key(&mut app, 'V');
    key(&mut app, 'j');
    key(&mut app, 'y');
    let before = yanked(&app);

    assert!(app.apply_older(numbered(1..=9)));
    key(&mut app, 'p');

    assert_eq!(yanked(&app), before, "and the paste is the same text");
    assert_eq!(app.input.line.text(), before.join("\n"));
}

#[test]
fn p_with_nothing_yanked_says_so() {
    let mut app = App::mock();

    key(&mut app, 'p');

    assert!(
        app.ui.status.contains("nothing has been yanked"),
        "got {:?}",
        app.ui.status
    );
    assert_eq!(app.ui.focus, Focus::Conversation, "and no line was opened");
}

/// A yank is about this conversation, so opening another one forgets it —
/// the same discipline as the search and the selection.
#[test]
fn opening_another_conversation_forgets_what_was_yanked() {
    let mut app = selecting_message_one(false);
    key(&mut app, 'y');

    app.select_chat(1);

    assert!(yanked(&app).is_empty());
}

/// A yank is offered to the system clipboard as well as kept in the register,
/// and taking it is a hand-over like every other one here: once, not twice.
#[test]
fn a_yank_is_offered_to_the_clipboard_and_taken_once() {
    let mut app = App::mock();
    assert_eq!(app.take_clipboard(), None, "nothing has been yanked yet");

    go_to_top(&mut app);
    key(&mut app, 'V');
    key(&mut app, 'j');
    key(&mut app, 'y');

    assert_eq!(
        app.take_clipboard().as_deref(),
        Some("Hey, is the build green?\nYes — clippy is happy."),
        "the whole of the register, which is what a yank is for"
    );
    assert_eq!(app.take_clipboard(), None, "and it is gone once taken");
}

/// A yank in the line is a yank: the line's `y` fills the same slot the
/// conversation's does, and the caller that owns the terminal drains it the
/// same way. One seam, two producers.
#[test]
fn a_yank_in_the_line_is_offered_to_the_clipboard_and_taken_once() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "héllo");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Char('0')));
    app.handle_key(press(KeyCode::Char('v')));
    app.handle_key(press(KeyCode::Char('l')));
    app.handle_key(press(KeyCode::Char('l')));
    app.handle_key(press(KeyCode::Char('y')));

    assert_eq!(
        app.take_clipboard().as_deref(),
        Some("hél"),
        "the line's yank, multi-byte characters and all"
    );
    assert_eq!(app.take_clipboard(), None, "and it is drained once");
}

/// A word motion on multi-byte text runs, and the caret it leaves is on a
/// character boundary — the snap after every key is what makes that so.
#[test]
fn a_word_motion_on_non_ascii_text_runs_and_says_nothing() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "héllo wörld");
    app.handle_key(press(KeyCode::Esc));

    app.handle_key(press(KeyCode::Char('w')));

    assert_eq!(app.input.line.text(), "héllo wörld", "and it only moved");
    assert!(
        app.input
            .line
            .text()
            .is_char_boundary(app.input.line.caret()),
        "onto a character: {:?}",
        app.input.line.caret()
    );
    assert!(
        !app.ui.status.contains("not built yet"),
        "and nothing is owed the reader: {:?}",
        app.ui.status
    );
}

/// Behind an operator a word motion on non-ASCII text runs in the wrapper
/// and deletes the word, with no refusal.
#[test]
fn a_word_motion_behind_an_operator_on_non_ascii_text_deletes_the_word() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "héllo wörld");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Char('0')));
    app.handle_key(press(KeyCode::Char('d')));

    app.handle_key(press(KeyCode::Char('w')));

    assert_eq!(app.input.line.text(), "wörld");
    assert!(
        !app.ui.status.contains("not built yet"),
        "and nothing is owed the reader: {:?}",
        app.ui.status
    );
}

/// The register is the half that always works; the clipboard is a courtesy
/// whose terminal may or may not honour it, so nothing about a yank depends on
/// the offer having been taken.
#[test]
fn a_yank_survives_its_clipboard_offer_being_never_taken() {
    let mut app = selecting_message_one(false);
    key(&mut app, 'y');

    let _offer = app.take_clipboard();

    assert_eq!(
        yanked(&app),
        vec!["Hey, is the build green?".to_owned()],
        "the register is what is left whatever happened to the offer"
    );
}

/// Two refusals, and a reader who cannot tell them apart cannot tell what to
/// select instead.
#[test]
fn a_visual_r_is_refused_and_says_which_way() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');
    for _ in 0..5 {
        key(&mut app, 'l');
    }

    key(&mut app, 'r');

    assert_eq!(app.ui.mode, Mode::Normal, "a refusal still answers the key");
    assert_eq!(app.selection(), None);
    assert_eq!(
        app.status_text(),
        "quoting a reply is not built yet",
        "a selection inside one message is the case a quote would serve"
    );
    assert_eq!(app.ui.focus, Focus::Conversation, "and no line was opened");
}

#[test]
fn a_visual_r_over_several_messages_is_refused_for_the_other_reason() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'V');
    key(&mut app, 'j');

    key(&mut app, 'r');

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(
        app.status_text(),
        "a reply can only quote words inside one message",
        "there is no wire representation for quoting five messages"
    );
}

/// `r` in Normal is a plain reply with no quote, and is not affected by any of
/// the above.
#[test]
fn a_normal_r_still_opens_a_plain_reply() {
    let mut app = App::mock();
    go_to_top(&mut app);

    key(&mut app, 'r');

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::Reply);
    assert_eq!(app.conversation.reply_to, Some(1));
}

#[test]
fn p_is_not_bound_in_visual_mode() {
    let mut app = selecting_message_one(false);

    key(&mut app, 'p');

    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "replacing a selection with the reader's own text is a destructive reading \
         of a key that looks additive, so it does nothing here"
    );
    assert!(yanked(&app).is_empty());
    assert_eq!(app.ui.mode, Mode::Visual, "and the selection is untouched");
}

// ---- deleting, and the confirm --------------------------------------

// ---- deleting, and the confirm --------------------------------------

/// A conversation holding exactly these turns: an identifier and whose it is.
///
/// The sample data alternates which side sent each message, so a run of two
/// from the same side — which is the ordinary shape of a conversation, and the
/// only way to reach the "all yours" and "all theirs" wordings — is not
/// something it can say.
fn conversation(turns: &[(i64, bool)]) -> App {
    let mut app = App::new();
    app.set_chats(mock_chats());
    app.select_chat(0);
    app.apply_latest(
        turns
            .iter()
            .map(|(id, outgoing)| Message {
                id: *id,
                chat_id: MOCK_CHAT,
                text: Cow::Borrowed("text"),
                timestamp: 0,
                status: MessageStatus::Received,
                is_outgoing: *outgoing,
                reply_to: None,
                media: None,
                is_service: false,
                media_id: None,
            })
            .collect(),
    );
    app
}

/// Three of the reader's own, then two of theirs.
fn one_way_then_the_other() -> App {
    conversation(&[(1, true), (2, true), (3, true), (4, false), (5, false)])
}

/// Moves the cursor down onto the message with this identifier.
///
/// Forward only, which is all these tests need: they all start at the top.
/// Bounded, so a target that is behind the cursor fails the test rather than
/// hanging the suite.
fn cursor_onto(app: &mut App, id: i64) {
    for _ in 0..=app.conversation.conversation.window.len() {
        if reading(app) == Some(id) {
            return;
        }
        key(app, 'j');
    }

    panic!(
        "no message {id} below the cursor: it holds {:?}",
        reading(app)
    );
}

/// A linewise selection from the first message to the last.
fn spanning_all(app: &mut App) {
    go_to_top(app);
    key(app, 'V');
    while app.conversation.vim.cursor() + 1 < app.conversation.conversation.window.len() {
        key(app, 'j');
    }
}

/// The identifiers a pending deletion would ask the server for.
fn asked_to_delete(app: &App) -> Vec<i64> {
    match &app.conversation.confirm {
        Some(ConfirmKind::DeleteMessages { ids, .. }) => ids.clone(),
        other => panic!("expected a deletion to be waiting, got {other:?}"),
    }
}

#[test]
fn q_asks_before_quitting() {
    let mut app = App::mock();

    key(&mut app, 'q');

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.conversation.confirm, Some(ConfirmKind::Quit));
    assert!(!app.ui.should_quit);
    assert_eq!(app.status_text(), QUIT_PROMPT);
}

/// The command asks the same question as the key, because they are the same
/// request written down.
#[test]
fn the_command_quit_asks_too() {
    let mut app = App::mock();

    run_command_line(&mut app, "q");

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.conversation.confirm, Some(ConfirmKind::Quit));
    assert!(!app.ui.should_quit);
}

#[test]
fn y_on_the_quit_prompt_quits_and_asks_the_network_for_nothing() {
    let mut app = App::mock();

    key(&mut app, 'q');
    key(&mut app, 'y');

    assert!(app.ui.should_quit);
    assert_eq!(app.conversation.confirm, None);
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(app.outbox.actions.is_empty());
}

/// Either way of saying no, and neither of them is a third key: `Esc` is
/// how a reader abandons a question they have read past the end of.
#[test]
fn n_and_esc_keep_the_program_running() {
    for answer in [
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    ] {
        let mut app = App::mock();

        key(&mut app, 'q');
        app.handle_key(answer);

        assert!(!app.ui.should_quit, "{answer:?} quit");
        assert_eq!(
            app.conversation.confirm, None,
            "{answer:?} left the prompt up"
        );
        assert_eq!(app.ui.mode, Mode::Normal, "{answer:?} left the mode alone");
    }
}

#[test]
fn q_asks_before_quitting_from_the_chat_list() {
    let mut app = on_the_chat_list();

    key(&mut app, 'q');

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.conversation.confirm, Some(ConfirmKind::Quit));
    assert!(!app.ui.should_quit);
    assert_eq!(app.status_text(), QUIT_PROMPT);
}

#[test]
fn y_on_the_quit_prompt_quits_from_the_chat_list() {
    let mut app = on_the_chat_list();

    key(&mut app, 'q');
    key(&mut app, 'y');

    assert!(app.ui.should_quit);
    assert_eq!(app.conversation.confirm, None);
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(app.outbox.actions.is_empty());
}

#[test]
fn n_and_esc_cancel_quit_from_the_chat_list() {
    for answer in [
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    ] {
        let mut app = on_the_chat_list();

        key(&mut app, 'q');
        app.handle_key(answer);

        assert!(!app.ui.should_quit, "{answer:?} quit");
        assert_eq!(
            app.conversation.confirm, None,
            "{answer:?} left the prompt up"
        );
        assert_eq!(app.ui.mode, Mode::Normal, "{answer:?} left the mode alone");
    }
}

#[test]
fn q_on_the_input_line_types_without_asking_to_quit() {
    let mut app = App::mock();
    key(&mut app, 'i');
    assert_eq!(app.ui.focus, Focus::Input);

    key(&mut app, 'q');

    assert_eq!(app.input.line.text(), "q");
    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.conversation.confirm, None);
    assert!(!app.ui.should_quit);
}

#[test]
fn q_from_the_chat_list_clears_a_pending_g() {
    let mut app = on_the_chat_list();

    app.handle_key(press(KeyCode::Char('G')));
    app.handle_key(press(KeyCode::Char('g')));
    app.handle_key(press(KeyCode::Char('q')));
    app.handle_key(press(KeyCode::Char('n')));
    app.handle_key(press(KeyCode::Char('g')));
    assert_eq!(
        app.list.selected_chat, 2,
        "the `g` after dismissing `q` starts a sequence rather than finishing one"
    );

    app.handle_key(press(KeyCode::Char('g')));
    assert_eq!(app.list.selected_chat, 0);
}

/// The one key that does not ask, and the reason it is not asked about.
#[test]
fn ctrl_c_still_quits_at_once() {
    let mut app = App::mock();

    app.handle_key(press_ctrl('c'));

    assert!(app.ui.should_quit);
    assert_eq!(app.conversation.confirm, None);
}

#[test]
fn d_asks_to_delete_the_message_under_the_cursor() {
    let mut app = App::mock();
    // The newest sample message is one of theirs.
    assert_eq!(reading(&app), Some(10));

    key(&mut app, 'd');

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(asked_to_delete(&app), vec![10]);
    assert_eq!(app.status_text(), DELETE_INCOMING_PROMPT);
}

/// `dd` is `d` with no second press to distinguish, so a reader who types it
/// gets the same answer.
#[test]
fn dd_asks_about_the_same_message_d_does() {
    let mut app = App::mock();

    key(&mut app, 'd');
    assert_eq!(app.ui.mode, Mode::Confirm);

    app.handle_key(press(KeyCode::Char('n')));
    key(&mut app, 'd');
    assert_eq!(app.ui.mode, Mode::Confirm);
    key(&mut app, 'd');

    assert_eq!(asked_to_delete(&app), vec![10], "and so does `dd`");
}

#[test]
fn a_motion_then_dd_deletes_the_message_the_cursor_is_on() {
    let mut app = App::mock();
    go_to_top(&mut app);

    key(&mut app, 'j');
    key(&mut app, 'd');
    assert_eq!(asked_to_delete(&app), vec![2]);
    key(&mut app, 'y');

    assert_eq!(
        app.take_action(),
        Some(Action::Delete {
            chat_id: MOCK_CHAT,
            message_ids: vec![2],
        }),
        "the message the cursor was on when the `d` landed, and not the one \
         it was on before the `j`"
    );
}

/// The asymmetry this whole feature is built on: a deletion accepts the other
/// side's message, and the prompt says which side it is about.
#[test]
fn a_deletion_accepts_an_outgoing_message_and_the_prompt_names_that_side() {
    let mut app = App::mock();
    key(&mut app, 'k');
    assert_eq!(reading(&app), Some(9), "an outgoing message");

    key(&mut app, 'd');

    assert_eq!(app.status_text(), DELETE_OUTGOING_PROMPT);
}

/// With no latch there is nothing for a stray key to disturb, and a second `d`
/// is a second question about whatever is under the cursor then — not the end
/// of a two-key sequence over the first one's message.
#[test]
fn two_ds_are_two_questions_and_nothing_else_is_half_of_one() {
    let mut app = App::mock();

    key(&mut app, 'x');
    assert_eq!(
        app.ui.mode,
        Mode::Normal,
        "an unbound key is not half of a `dd`"
    );

    key(&mut app, 'd');
    assert_eq!(asked_to_delete(&app), vec![10]);
    key(&mut app, 'n');

    key(&mut app, 'k');
    key(&mut app, 'd');
    assert_eq!(asked_to_delete(&app), vec![9]);
}

#[test]
fn a_page_then_d_deletes_where_the_page_landed() {
    let mut app = App::mock();
    go_to_top(&mut app);

    app.handle_key(press_ctrl('d'));
    let after = reading(&app).expect("a message is on screen");

    key(&mut app, 'd');

    assert_eq!(asked_to_delete(&app), vec![after]);
}

#[test]
fn a_visual_d_asks_for_every_message_the_selection_covers() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, 3);

    key(&mut app, 'd');

    assert_eq!(asked_to_delete(&app), vec![1, 2, 3], "oldest first");
    assert_eq!(
        app.status_text(),
        delete_mixed_prompt(2, 1),
        "a range that mixes both sides says which is which"
    );
}

/// A selection inside one message deletes the whole of it: a partial message
/// is not something the protocol can do, and half a deletion is not something
/// the reader would recognise afterwards.
#[test]
fn a_text_selection_deletes_the_whole_message_it_is_in() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'v');
    for _ in 0..5 {
        key(&mut app, 'l');
    }

    key(&mut app, 'd');

    assert_eq!(
        asked_to_delete(&app),
        vec![1],
        "all of it, not the five characters"
    );
}

#[test]
fn a_selection_of_only_the_reader_s_own_messages_counts_them() {
    let mut app = conversation(&[(1, true), (2, true), (3, true)]);
    spanning_all(&mut app);

    key(&mut app, 'd');

    assert_eq!(app.status_text(), delete_yours_prompt(3));
}

#[test]
fn a_selection_of_only_their_messages_counts_them() {
    let mut app = conversation(&[(1, false), (2, false), (3, false), (4, false)]);
    spanning_all(&mut app);

    key(&mut app, 'd');

    assert_eq!(app.status_text(), delete_theirs_prompt(4));
}

/// A placeholder is a local stand-in for a send the server has not
/// acknowledged, so naming one would have the whole request refused and take
/// the real messages down with it. It is left out — and said.
#[test]
fn a_selection_with_some_placeholders_skips_them_and_says_how_many() {
    let mut app = conversation(&[(1, false), (2, false), (3, false)]);
    submit(&mut app, "hi");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, placeholder);

    key(&mut app, 'd');

    assert_eq!(asked_to_delete(&app), vec![1, 2, 3]);
    assert!(
        app.status_text().ends_with("· 1 never sent"),
        "and the prompt says what it left out: {}",
        app.status_text()
    );
}

/// A selection of nothing but placeholders has nothing to ask for, and the
/// refusal keeps the distinction between a send still on its way and one that
/// failed: only the second has a `D`.
#[test]
fn a_selection_of_only_placeholders_is_refused() {
    let mut app = conversation(&[(1, false)]);
    submit(&mut app, "hi");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    go_to_top(&mut app);
    cursor_onto(&mut app, placeholder);
    key(&mut app, 'V');

    key(&mut app, 'd');

    assert_eq!(app.ui.mode, Mode::Normal, "no confirm is raised");
    assert!(
        app.ui.status.contains("still on its way"),
        "got {:?}",
        app.ui.status
    );

    app.fail_send(placeholder, "boom".to_owned());
    key(&mut app, 'd');

    assert_eq!(app.ui.mode, Mode::Normal, "and still none");
    assert!(
        app.ui.status.contains("D dismisses"),
        "a failed message points at the key that clears it: {:?}",
        app.ui.status
    );
}

/// A placeholder for a send in flight is numbered below zero and sits at the
/// *end* of the window, so the numbers between the two ends of a selection say
/// something different from what the selection covers. Reading coverage off the
/// identifiers deleted the wrong messages.
#[test]
fn a_selection_reaching_a_placeholder_covers_the_window_positions() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, placeholder);

    assert_eq!(
        app.covered(app.selection()),
        0..11,
        "from the first message to the placeholder, which is the last position"
    );

    key(&mut app, 'd');

    assert_eq!(
        asked_to_delete(&app),
        (1..=10).collect::<Vec<i64>>(),
        "the ten between them, and not the one the identifier span names"
    );
}

/// Everything the wording needs is captured when the prompt is raised, so
/// nothing that happens to the selection while the prompt is up can change
/// what `y` deletes. A page landing under a range, a focus change, a
/// conversation change: all of it moves what the reader is looking at, and
/// re-deriving the selection at `y` time would delete that instead.
#[test]
fn a_confirmation_hands_over_what_it_captured_and_not_the_selection_now() {
    let mut app = one_way_then_the_other();
    spanning_all(&mut app);
    key(&mut app, 'd');
    assert_eq!(asked_to_delete(&app), vec![1, 2, 3, 4, 5]);

    app.set_selection(Selection::at(5, None));

    key(&mut app, 'y');

    assert_eq!(
        app.take_action(),
        Some(Action::Delete {
            chat_id: MOCK_CHAT,
            message_ids: vec![1, 2, 3, 4, 5],
        })
    );
}

#[test]
fn a_forward_covers_every_message_in_the_selection_oldest_first() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, 3);

    let selection = *app.selection().expect("a selection is up");
    let forwarding = app
        .conversation
        .forwardable(&selection)
        .expect("three numbered messages can be forwarded");

    assert_eq!(forwarding.ids, vec![1, 2, 3]);
    assert_eq!(forwarding.skipped, 0);
}

#[test]
fn a_forward_leaves_out_placeholders_and_counts_them() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, placeholder);

    let selection = *app.selection().expect("a selection is up");
    let forwarding = app
        .conversation
        .forwardable(&selection)
        .expect("the numbered messages can be forwarded");

    assert_eq!(forwarding.ids, (1..=10).collect::<Vec<i64>>());
    assert_eq!(
        forwarding.skipped, 1,
        "the placeholder is counted, not sent"
    );
}

#[test]
fn a_forward_of_nothing_but_placeholders_is_refused_with_the_reason() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    app.set_selection(Selection::at(placeholder, None));

    let selection = *app.selection().expect("a selection is up");

    assert_eq!(app.conversation.forwardable(&selection), None);
    assert_eq!(
        app.conversation.refuse_forward(&selection),
        "that message is still on its way, so it cannot be forwarded"
    );
}

/// `s` in Visual opens the picker over the selection, and what it will forward
/// is captured then: the picker is the question, and the selection is the answer
/// the reader gave.
#[test]
fn s_in_visual_opens_the_picker_over_the_selection() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, 3);

    key(&mut app, 's');

    let pick = app.conversation.picking().expect("the picker is up");
    assert_eq!(pick.chat_id, MOCK_CHAT);
    assert_eq!(pick.message_ids, vec![1, 2, 3]);
    assert_eq!(
        app.ui.mode,
        Mode::Visual,
        "the selection is still up under it"
    );
}

/// The forward goes where it was captured, and the picker's `Enter` ends the
/// selection the way `y` ends a deletion.
#[test]
fn a_forward_hands_over_what_it_captured_and_not_the_selection_now() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, 3);
    key(&mut app, 's');

    app.set_selection(Selection::at(5, None));

    app.handle_key(press(KeyCode::Enter));

    let dest = app.chats()[0].id;
    assert_eq!(
        app.take_action(),
        Some(Action::Forward {
            chat_id: MOCK_CHAT,
            message_ids: vec![1, 2, 3],
            dest_chat_id: dest,
        })
    );
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(app.selection().is_none(), "the selection clears to Normal");
}

/// `f` in Normal forwards the message under the cursor, and `Esc` puts the picker
/// away and leaves that selection for the reader.
#[test]
fn f_in_normal_forwards_the_cursor_message_and_esc_keeps_the_selection() {
    let mut app = App::mock();
    go_to_top(&mut app);

    key(&mut app, 'f');

    assert_eq!(
        app.conversation
            .picking()
            .map(|pick| pick.message_ids.clone()),
        Some(vec![1])
    );

    app.handle_key(press(KeyCode::Esc));

    assert!(
        app.conversation.picking().is_none(),
        "the picker is put away"
    );
    assert!(
        app.selection().is_some(),
        "and the selection is still there"
    );
    assert_eq!(app.ui.mode, Mode::Visual);
    assert_eq!(app.take_action(), None, "nothing was queued");
}

/// Opens the picker over the first message, from the top of the sample
/// conversation.
fn forward_picker_up() -> App {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'f');
    app
}

/// The chat the picker's cursor is on.
fn picker_on(app: &App) -> usize {
    app.conversation
        .picking()
        .expect("the picker is up")
        .selected
}

/// `j` and the arrows walk the chats, wrapping at the end, and do not move the
/// reader's place in the messages.
#[test]
fn j_and_down_walk_the_chats_and_wrap_at_the_end() {
    let mut app = forward_picker_up();
    let chats = app.chats().len();
    assert!(chats >= 3, "the sample has chats to walk");
    let place = reading(&app);

    key(&mut app, 'j');
    assert_eq!(picker_on(&app), 1);
    app.handle_key(press(KeyCode::Down));
    assert_eq!(picker_on(&app), 2);
    key(&mut app, 'j');
    assert_eq!(picker_on(&app), 0, "past the last chat wraps to the first");

    assert_eq!(
        reading(&app),
        place,
        "the messages did not move under the picker"
    );
}

#[test]
fn k_and_up_walk_back_and_wrap_at_the_top() {
    let mut app = forward_picker_up();
    let last = app.chats().len() - 1;

    key(&mut app, 'k');
    assert_eq!(
        picker_on(&app),
        last,
        "above the first chat wraps to the last"
    );
    app.handle_key(press(KeyCode::Up));
    assert_eq!(picker_on(&app), last - 1);
}

/// `Enter` forwards into the chat the picker is on, and does not open it.
#[test]
fn enter_forwards_into_the_chat_the_picker_is_on_and_does_not_open_it() {
    let mut app = forward_picker_up();
    let open_before = app.conversation.conversation.window.chat_id;
    key(&mut app, 'j');
    key(&mut app, 'j');
    let dest = app.chats()[2].id;

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::Forward {
            chat_id: MOCK_CHAT,
            message_ids: vec![1],
            dest_chat_id: dest,
        })
    );
    assert_eq!(
        app.conversation.conversation.window.chat_id, open_before,
        "the conversation stays open where it was"
    );
}

/// The status line names the picker's keys while it is up. Once the picker is
/// put away the selection's own note is back, and the Visual hint names `s`.
#[test]
fn the_picker_and_the_visual_hint_name_their_keys() {
    let mut app = forward_picker_up();
    assert_eq!(
        app.status_text(),
        "VISUAL  j/k: choose  \u{23ce}: forward  Esc: cancel"
    );

    app.handle_key(press(KeyCode::Esc));

    assert_eq!(
        crate::widgets::input_bar::hint(&app),
        " d: delete  y: yank  s: forward  r: reply  Esc: cancel",
        "the Visual hint is the one the selection's note stands in front of"
    );
    assert_eq!(app.status_text(), "1 message(s) selected — Esc clears");
}

/// The picker owns every key while it is up: a `d` must not turn the forward
/// into a deletion of the same selection.
#[test]
fn keys_other_than_the_pickers_do_not_reach_the_selection_while_it_is_up() {
    let mut app = App::mock();
    go_to_top(&mut app);
    key(&mut app, 'V');
    key(&mut app, 's');

    key(&mut app, 'd');

    assert!(
        app.conversation.picking().is_some(),
        "the picker is still up"
    );
    assert_eq!(app.ui.mode, Mode::Visual, "and no deletion was asked for");
}

/// A selection of nothing but placeholders opens no picker, and says why.
#[test]
fn a_forward_of_only_placeholders_opens_no_picker() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    app.set_selection(Selection::at(placeholder, None));
    app.ui.set_mode(Mode::Visual);

    key(&mut app, 's');

    assert!(app.conversation.picking().is_none());
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(
        app.ui.status.contains("still on its way"),
        "the refusal says why: {:?}",
        app.ui.status
    );
}

/// Placeholders are left out of a forward, and the count is said on the status
/// line once the forward is on its way.
#[test]
fn a_forward_leaves_placeholders_out_and_says_how_many() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    assert_eq!(app.take_action(), None, "text sends use the outbox");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    go_to_top(&mut app);
    key(&mut app, 'V');
    cursor_onto(&mut app, placeholder);
    key(&mut app, 's');

    app.handle_key(press(KeyCode::Enter));

    let dest = app.chats()[0].id;
    assert_eq!(
        app.take_action(),
        Some(Action::Forward {
            chat_id: MOCK_CHAT,
            message_ids: (1..=10).collect(),
            dest_chat_id: dest,
        })
    );
    assert_eq!(app.ui.status, "1 not sent yet, left out");
}

#[test]
fn editing_a_message_that_has_not_been_sent_or_is_not_yours_is_refused() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    let id = app.next_queued_send().expect("the send is queued").temp_id;

    app.handle_key(press(KeyCode::Char('e')));
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(
        app.ui.status.contains("hasn't been sent yet"),
        "got {:?}",
        app.ui.status
    );

    app.fail_send(id, "boom".to_owned());
    app.handle_key(press(KeyCode::Char('e')));
    assert!(
        app.ui.status.contains("hasn't been sent yet"),
        "a failed send is refused on the same fact: {:?}",
        app.ui.status
    );

    // Step back off the placeholder to a message that came from them.
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(
        reading(&app),
        Some(10),
        "the newest sample message is incoming"
    );
    app.handle_key(press(KeyCode::Char('e')));
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(
        app.ui.status.contains("only edit your own"),
        "got {:?}",
        app.ui.status
    );
}

// ---- composing a reply and an edit ---------------------------------

#[test]
fn r_opens_a_reply_to_the_message_under_the_cursor() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9));

    app.handle_key(press(KeyCode::Char('r')));
    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::Reply);
    assert_eq!(app.conversation.reply_to, Some(9));

    type_text(&mut app, "sure");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.next_queued_send(),
        Some(crate::OutboxSend {
            chat_id: MOCK_CHAT,
            temp_id: -1,
            text: "sure".to_owned(),
            reply_to: Some(9),
            failure: None,
            sending: false,
        })
    );
}

#[test]
fn e_opens_the_cursor_s_own_message_for_editing() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9), "an outgoing message");

    app.handle_key(press(KeyCode::Char('e')));
    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::Edit);
    assert_eq!(app.conversation.editing, Some(9));
    assert!(
        app.input.line.text().starts_with("No pressure then :)"),
        "the buffer opens with the message's text: {:?}",
        app.input.line.text()
    );

    type_text(&mut app, "!");
    app.handle_key(press(KeyCode::Enter));

    let Some(Action::Edit {
        chat_id,
        message_id,
        text,
    }) = app.take_action()
    else {
        panic!("an edit is handed to the caller");
    };
    assert_eq!(chat_id, MOCK_CHAT);
    assert_eq!(message_id, 9);
    assert!(text.starts_with("No pressure then :)"), "got {text:?}");
}

// ---- reacting to a message -----------------------------------------

/// The chip this account's own reaction adds, so the strip has one to take back
/// and one it did not choose.
fn reaction(emoticon: &str, count: u32, chosen: bool) -> ReactionCount {
    ReactionCount {
        reaction: Reaction::Emoticon(emoticon.to_owned()),
        count,
        chosen,
    }
}

/// Gives the open conversation's message `id` these reactions, through the view's
/// own event: the strip is filled by history and replaced by the live update, and
/// a test that reached past both would pass on a state nothing can produce.
fn carrying(app: &mut App, id: i64, reactions: Vec<ReactionCount>) {
    let _ = app
        .conversation
        .conversation
        .apply_event(&UpdateEvent::ReactionsChanged {
            chat_id: MOCK_CHAT,
            message_id: id,
            reactions,
        });
}

/// `+` opens the reaction line for the message under the cursor, and `Enter` hands
/// the glyph to the caller. Nothing is applied locally: the strip waits for the
/// server's echo.
#[test]
fn plus_opens_a_reaction_line_for_the_message_under_the_cursor() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9));

    app.handle_key(press(KeyCode::Char('+')));

    assert_eq!(app.ui.focus, Focus::Input, "the line has the keys");
    assert_eq!(app.input.line.purpose(), PromptKind::React);
    assert_eq!(
        crate::widgets::input_bar::title(&app),
        " Reaction ",
        "and the bar names what it is for"
    );
    assert!(
        app.conversation.conversation.reactions(9).is_empty(),
        "the strip is not written here: the server's echo fills it"
    );

    type_text(&mut app, "👍");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::React {
            chat_id: MOCK_CHAT,
            message_id: 9,
            emoticon: Some("👍".to_owned()),
        })
    );
    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "and the line gives the screen back"
    );
}

/// `+` on a message still on its way out opens nothing: a placeholder has no
/// identifier Telegram knows, so the request could only be refused.
#[test]
fn plus_on_an_unsent_message_opens_nothing() {
    let mut app = conversation(&[(1, false)]);
    submit(&mut app, "hi");
    let placeholder = app.next_queued_send().expect("the send is queued").temp_id;
    go_to_top(&mut app);
    cursor_onto(&mut app, placeholder);

    key(&mut app, '+');

    assert_eq!(app.ui.focus, Focus::Conversation, "the line stays shut");
    assert_eq!(app.take_action(), None, "and nothing is asked for");
}

/// The prompt belongs to the message it opened on, not to the cursor: the row list
/// can move under an open line.
#[test]
fn the_reaction_line_belongs_to_the_message_it_opened_on() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    app.handle_key(press(KeyCode::Char('+')));
    assert_eq!(reading(&app), Some(9));

    // A page landing under the open line moves the cursor, and the line is still
    // the reader's answer to the message they pressed `+` on.
    app.conversation.vim.set_cursor(0);
    assert_eq!(reading(&app), Some(1));

    type_text(&mut app, "🔥");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::React {
            chat_id: MOCK_CHAT,
            message_id: 9,
            emoticon: Some("🔥".to_owned()),
        })
    );
}

/// A hyphen takes this account's own reaction back, and only when it has one.
#[test]
fn a_hyphen_removes_the_reaction_this_account_left() {
    let mut app = App::mock();
    carrying(&mut app, 10, vec![reaction("👍", 2, true)]);

    app.handle_key(press(KeyCode::Char('+')));
    type_text(&mut app, "-");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::React {
            chat_id: MOCK_CHAT,
            message_id: 10,
            emoticon: None,
        }),
        "removal is the absence of an emoticon, and the count drops from the echo"
    );
}

/// Both refusals are the status line's, and both leave the line open with the text
/// in it: the reader has just typed something the prompt would not take.
#[test]
fn a_reaction_line_takes_one_glyph_and_refuses_anything_else() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('+')));

    app.handle_key(press(KeyCode::Enter));
    assert_eq!(
        app.status_text(),
        "Type one emoji to react.",
        "nothing typed"
    );
    assert_eq!(app.take_action(), None, "and nothing was sent");
    assert_eq!(
        app.input.line.purpose(),
        PromptKind::React,
        "the line stays open on its own refusal"
    );

    type_text(&mut app, "👍🔥");
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(
        app.status_text(),
        "Type one emoji to react.",
        "two glyphs are two reactions"
    );
    assert_eq!(app.take_action(), None);
}

#[test]
fn a_hyphen_with_no_chip_of_the_reader_s_own_is_refused() {
    let mut app = App::mock();
    carrying(&mut app, 10, vec![reaction("👍", 2, false)]);

    app.handle_key(press(KeyCode::Char('+')));
    type_text(&mut app, "-");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.status_text(),
        "You have not reacted to this message.",
        "the answer is known, so the wire is not asked"
    );
    assert_eq!(app.take_action(), None);
}

/// One glyph is not enough: a glyph Telegram would not take is refused on the
/// status line, nothing is queued, and the reader can fix the line in place.
#[test]
fn a_reaction_line_refuses_an_emoji_outside_the_set() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('+')));

    type_text(&mut app, "👨‍👩‍👧");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.status_text(),
        "That emoji is not a reaction.",
        "the refusal is bright, like the two above it"
    );
    assert_eq!(app.take_action(), None, "nothing was queued");
    assert_eq!(
        app.take_action(),
        None,
        "and nothing was queued a second time"
    );
    assert_eq!(
        app.input.line.purpose(),
        PromptKind::React,
        "the line stays open on its own refusal"
    );
    assert_eq!(
        app.input.line.text(),
        "👨‍👩‍👧",
        "with the refused glyph still in it"
    );
}

/// A glyph in the set leaves as the set's own string.
#[test]
fn a_reaction_line_sends_a_supported_emoji() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('+')));

    type_text(&mut app, "👍");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::React {
            chat_id: MOCK_CHAT,
            message_id: 10,
            emoticon: Some("👍".to_owned()),
        })
    );
}

/// The reader's `❤️` carries U+FE0F; the set's `❤` does not. What leaves the
/// process is the set's string, not the reader's lookalike.
#[test]
fn a_reaction_line_sends_the_set_glyph_for_a_variation_selector() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('+')));

    type_text(&mut app, "❤️");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::React {
            chat_id: MOCK_CHAT,
            message_id: 10,
            emoticon: Some("❤".to_owned()),
        })
    );
}

/// A supported glyph of several code points is one reaction, not several.
#[test]
fn a_reaction_can_be_a_grapheme_of_several_code_points() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('+')));

    type_text(&mut app, "👨‍💻");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::React {
            chat_id: MOCK_CHAT,
            message_id: 10,
            emoticon: Some("👨‍💻".to_owned()),
        })
    );
}

/// `+` with no message under the cursor opens nothing, and `p` is still paste.
#[test]
fn plus_with_no_message_opens_nothing_and_p_is_still_paste() {
    let mut app = App::mock();
    app.conversation.conversation.window.replace(Vec::new());
    app.conversation.vim.set_total(0);

    app.handle_key(press(KeyCode::Char('+')));
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.take_action(), None);

    app.handle_key(press(KeyCode::Char('p')));
    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "paste has nothing to paste"
    );
    assert_eq!(app.input.line.purpose(), PromptKind::Message);
}

// ---- pinning a message ---------------------------------------------

/// Marks the messages `ids` as pinned in the conversation, as the server's
/// update does, and hands back nothing: the marker and the list are drawn from
/// this set.
fn pinned(app: &mut App, ids: &[i64]) {
    let _ = app
        .conversation
        .conversation
        .apply_event(&UpdateEvent::PinChanged {
            chat_id: MOCK_CHAT,
            message_ids: ids.to_vec(),
            pinned: true,
        });
}

/// `P` pins the message under the cursor and says nothing: the marker appearing
/// is the answer.
#[test]
fn p_pins_the_message_under_the_cursor_without_a_word() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9));

    app.handle_key(press(KeyCode::Char('P')));

    assert_eq!(
        app.take_action(),
        Some(Action::PinMessage {
            chat_id: MOCK_CHAT,
            message_id: 9,
            pin: true,
        })
    );
    assert_eq!(app.ui.status, IDLE_STATUS, "the key says nothing");
    assert!(
        !app.conversation.conversation.is_pinned(9),
        "and nothing is applied locally: the marker waits for the server"
    );
}

/// The same key unpins a message that is pinned: one key, one toggle.
#[test]
fn p_unpins_a_message_that_is_already_pinned() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    pinned(&mut app, &[9]);

    app.handle_key(press(KeyCode::Char('P')));

    assert_eq!(
        app.take_action(),
        Some(Action::PinMessage {
            chat_id: MOCK_CHAT,
            message_id: 9,
            pin: false,
        })
    );
    assert_eq!(app.ui.status, IDLE_STATUS);
}

/// A window with nothing in it has no message to pin, so the key is a no-op
/// rather than a request the server could only refuse — and `p` is still paste.
#[test]
fn p_with_no_message_asks_for_nothing_and_p_is_still_paste() {
    let mut app = App::mock();
    app.conversation.conversation.window.replace(Vec::new());
    app.conversation.vim.set_total(0);

    app.handle_key(press(KeyCode::Char('P')));

    assert_eq!(app.take_action(), None);
    assert_eq!(app.ui.status, IDLE_STATUS);

    app.handle_key(press(KeyCode::Char('p')));
    assert_eq!(app.input.line.purpose(), PromptKind::Message, "p is paste");
}

/// `:pinned` opens the overlay for the open chat and asks for its pins, one ask
/// and no retry.
#[test]
fn the_pinned_command_opens_the_list_and_asks_for_it_once() {
    let mut app = App::mock();

    run_command_line(&mut app, "pinned");

    assert!(app.conversation.pinned.is_active());
    assert_eq!(
        app.take_action(),
        Some(Action::FetchPinned { chat_id: MOCK_CHAT })
    );
    assert_eq!(app.take_action(), None, "one ask, not a loop");
    assert_eq!(
        app.status_text(),
        crate::widgets::input_bar::PINNED_HINT,
        "and the row names the list's keys"
    );
}

/// `:pinned` with nothing open says so rather than opening an empty box.
#[test]
fn the_pinned_command_needs_an_open_conversation() {
    let mut app = App::mock();
    app.conversation.conversation = domain::history::ConversationView::new(0);

    run_command_line(&mut app, "pinned");

    assert!(!app.conversation.pinned.is_active());
    assert_eq!(app.take_action(), None);
    assert!(
        app.ui.status.contains("nothing"),
        "the refusal says what is missing: {:?}",
        app.ui.status
    );
}

/// Enter puts the cursor on the pin under it and closes the list: the list is a
/// place in the conversation, so choosing from it is a move.
#[test]
fn enter_on_a_pinned_row_jumps_to_the_message_and_closes() {
    let mut app = App::mock();
    pinned(&mut app, &[9]);
    run_command_line(&mut app, "pinned");
    assert_eq!(reading(&app), Some(10), "the reader starts at the newest");

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(reading(&app), Some(9), "the cursor is on the pin");
    assert!(!app.conversation.pinned.is_active(), "and the list is gone");
}

/// A pin older than the window is the pin the list exists for: Enter asks for a
/// page around it and closes, rather than doing nothing because the message is
/// not already loaded.
#[test]
fn enter_on_a_pin_the_window_does_not_hold_fetches_the_page_around_it() {
    let mut app = App::mock();
    pinned(&mut app, &[900]);
    run_command_line(&mut app, "pinned");
    let place = reading(&app);

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.pending_jump().map(|jump| (jump.target_id, jump.kind)),
        Some((900, JumpKind::Pinned)),
        "the page is asked for around the pin"
    );
    assert!(
        !app.conversation.pinned.is_active(),
        "and the list is gone: the reader chose"
    );
    assert_eq!(reading(&app), place, "the cursor moves when the page lands");
}

/// `j`/`k` walk the pins, `Esc` closes and leaves the reader where they were: the
/// list is a place in the conversation, so opening it never moved them.
#[test]
fn the_pinned_keys_walk_and_close_without_moving_the_reader() {
    let mut app = App::mock();
    pinned(&mut app, &[8, 9]);
    run_command_line(&mut app, "pinned");
    let place = reading(&app);

    key(&mut app, 'j');
    assert_eq!(app.conversation.pinned.selected(), 1);

    app.handle_key(press(KeyCode::Esc));

    assert!(!app.conversation.pinned.is_active());
    assert_eq!(reading(&app), place, "Esc left the cursor where it was");
}

/// A pin made while the list is open is a row it draws: the rows are the
/// conversation's, not a copy taken when the list opened.
#[test]
fn a_pin_made_while_the_list_is_open_is_a_row() {
    let mut app = App::mock();
    run_command_line(&mut app, "pinned");

    pinned(&mut app, &[7]);

    assert_eq!(
        app.conversation.conversation.pinned_newest_first(),
        vec![7],
        "the list reads the conversation's pins"
    );
}

// ---- translating a message -------------------------------------------

/// Gives the open conversation's message `id` this translation, as the answer
/// from the server does.
fn translated(app: &mut App, id: i64, text: &str, target: &str) {
    assert!(
        app.conversation.conversation.set_translation(
            id,
            Translation {
                text: text.to_owned(),
                source: None,
                target: target.to_owned(),
            },
        ),
        "the translation was expected to land"
    );
}

/// A charwise selection over a translated message moves through the words on the
/// screen, and copies them: the translation is what the reader is pointing at.
#[test]
fn a_charwise_selection_over_a_translation_reads_the_shown_text() {
    let mut app = App::mock();
    go_to_top(&mut app);
    let shown = "The side gate shuts at 21:30.";
    translated(&mut app, 1, shown, "en");

    key(&mut app, 'v');
    key(&mut app, '$');
    key(&mut app, 'y');

    assert_eq!(
        yanked(&app),
        vec!["The side gate shuts at 21:30".to_owned()],
        "`$` reaches the end of the translation, and the yank starts where the \
         selection did — not at the original's ninth character"
    );
    assert_eq!(app.selection(), None, "and the yank ends the selection");
}

/// `t` asks for the cursor's message in the configured language, and names it in
/// the request so nothing else has to guess.
#[test]
fn t_asks_for_the_cursor_s_message_in_the_configured_language() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9));

    app.handle_key(press(KeyCode::Char('t')));

    assert_eq!(
        app.take_action(),
        Some(Action::Translate {
            chat_id: MOCK_CHAT,
            message_id: 9,
            lang: "en".to_owned(),
        })
    );
    assert_eq!(
        app.ui.status, IDLE_STATUS,
        "the key says nothing either way"
    );
    assert!(
        app.conversation.conversation.translation(9).is_none(),
        "and nothing is drawn until the answer lands"
    );
}

/// The language is the reader's, not the build's: whatever the configuration
/// said is what the request carries.
#[test]
fn the_translation_language_is_the_one_that_was_configured() {
    let mut app = App::mock();
    app.conversation = app.conversation.with_translation_target("pt-BR");

    app.handle_key(press(KeyCode::Char('t')));

    assert_eq!(
        app.take_action(),
        Some(Action::Translate {
            chat_id: MOCK_CHAT,
            message_id: 10,
            lang: "pt-BR".to_owned(),
        })
    );
}

/// `t` again on a message already showing a translation takes it away, and asks
/// the server for nothing: the rendering is this client's.
#[test]
fn t_again_takes_the_translation_away_without_a_round_trip() {
    let mut app = App::mock();
    translated(&mut app, 10, "Bring the wire too.", "en");

    app.handle_key(press(KeyCode::Char('t')));

    assert!(
        app.conversation.conversation.translation(10).is_none(),
        "the message is back to its own words"
    );
    assert_eq!(app.take_action(), None, "and the wire was not asked");
}

/// `t` with no message under the cursor is a no-op, like `+` and `P`.
#[test]
fn t_with_no_message_asks_for_nothing() {
    let mut app = App::mock();
    app.conversation.conversation.window.replace(Vec::new());
    app.conversation.vim.set_total(0);

    app.handle_key(press(KeyCode::Char('t')));

    assert_eq!(app.take_action(), None);
    assert_eq!(app.ui.status, IDLE_STATUS);
}

/// The body draws the translation and the model keeps the message's own words:
/// toggling back is a matter of the view forgetting the answer, not of undoing a
/// write.
#[test]
fn the_message_keeps_its_own_text_through_a_translation() {
    let mut app = App::mock();
    let own = text_of(&app, 10).map(ToOwned::to_owned).expect("a message");

    translated(&mut app, 10, "Bring the wire too.", "en");

    let message = app
        .conversation
        .conversation
        .message(10)
        .expect("the message is in the window");
    assert_eq!(
        app.shown_body(message),
        "Bring the wire too.",
        "the body is the translation while it is shown"
    );
    assert_eq!(
        text_of(&app, 10),
        Some(own.as_str()),
        "and the message is untouched"
    );
}

/// An edit drops the translation, because the words it rendered are gone: the
/// body falls back to the message's own new text.
#[test]
fn an_edit_puts_the_message_s_own_words_back() {
    let mut app = App::mock();
    translated(&mut app, 10, "Bring the wire too.", "en");

    let _ = app
        .conversation
        .conversation
        .apply_event(&UpdateEvent::MessageEdited {
            chat_id: MOCK_CHAT,
            message_id: 10,
            new_text: std::borrow::Cow::Borrowed("edited after the translation"),
        });

    assert!(app.conversation.conversation.translation(10).is_none());
    let message = app
        .conversation
        .conversation
        .message(10)
        .expect("the message is in the window");
    assert_eq!(app.shown_body(message), "edited after the translation");
}

// ---- a message's revisions ------------------------------------------

/// Edits the message `id` to `text`, as the update from the server does.
fn edited(app: &mut App, id: i64, text: &'static str) {
    let _ = app
        .conversation
        .conversation
        .apply_event(&UpdateEvent::MessageEdited {
            chat_id: MOCK_CHAT,
            message_id: id,
            new_text: std::borrow::Cow::Borrowed(text),
        });
}

/// `:edits` opens the overlay on the cursor's message, with the blocks the
/// overlay draws counted in its title.
#[test]
fn the_edits_command_opens_the_revision_list_of_the_cursor_s_message() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9));
    edited(&mut app, 9, "middle");
    edited(&mut app, 9, "latest");

    run_command_line(&mut app, "edits");

    assert!(app.conversation.edit_history.is_active());
    assert_eq!(app.conversation.edit_history.message_id(), Some(9));
    assert_eq!(
        app.conversation
            .edit_history
            .len(&app.conversation.conversation),
        3,
        "the current text and the two revisions"
    );
    assert_eq!(
        app.status_text(),
        crate::widgets::input_bar::EDITS_HINT,
        "and the row names the list's keys"
    );
}

/// A message no revision was seen for still opens: "no revision was recorded" is
/// the answer, and a flash for it would leave the reader with nothing to read.
#[test]
fn the_edits_command_opens_on_a_message_with_no_revision() {
    let mut app = App::mock();

    run_command_line(&mut app, "edits");

    assert!(app.conversation.edit_history.is_active());
    assert_eq!(
        app.conversation
            .edit_history
            .len(&app.conversation.conversation),
        0,
        "nothing to walk, and the panel says why"
    );
}

/// With no message under the cursor there is nothing to list, so the command is a
/// refusal and opens nothing.
#[test]
fn the_edits_command_with_no_message_refuses_and_opens_nothing() {
    let mut app = App::mock();
    app.conversation.conversation.window.replace(Vec::new());
    app.conversation.vim.set_total(0);

    run_command_line(&mut app, "edits");

    assert!(!app.conversation.edit_history.is_active());
    assert!(
        app.ui.status.contains("no edits seen"),
        "the refusal says what is missing: {:?}",
        app.ui.status
    );
}

/// `j`/`k` walk the blocks and `Esc` closes, without moving the reader.
#[test]
fn the_revision_keys_walk_and_close_without_moving_the_reader() {
    let mut app = App::mock();
    edited(&mut app, 10, "middle");
    edited(&mut app, 10, "latest");
    run_command_line(&mut app, "edits");
    let place = reading(&app);

    key(&mut app, 'j');
    key(&mut app, 'j');
    key(&mut app, 'j');
    assert_eq!(
        app.conversation.edit_history.selected(),
        2,
        "three blocks, and the cursor stops at the last"
    );

    key(&mut app, 'k');
    assert_eq!(app.conversation.edit_history.selected(), 1);

    app.handle_key(press(KeyCode::Esc));

    assert!(!app.conversation.edit_history.is_active());
    assert_eq!(reading(&app), place, "Esc left the cursor where it was");
}

/// The overlay lists what it is given: an edit that lands while it is open is a
/// block it draws, because the revisions are the conversation's and not a copy.
#[test]
fn an_edit_that_lands_while_the_list_is_open_is_a_block() {
    let mut app = App::mock();
    edited(&mut app, 10, "middle");
    run_command_line(&mut app, "edits");
    let before = app
        .conversation
        .edit_history
        .len(&app.conversation.conversation);

    edited(&mut app, 10, "latest");

    assert_eq!(
        app.conversation
            .edit_history
            .len(&app.conversation.conversation),
        before + 1,
        "the revision that just arrived is one more block"
    );
}

/// One overlay at a time in the conversation column: opening the pinned list puts
/// the revision list away, and the other way round.
#[test]
fn only_one_overlay_holds_the_conversation_column() {
    let mut app = App::mock();
    edited(&mut app, 10, "middle");
    run_command_line(&mut app, "edits");
    assert!(app.conversation.edit_history.is_active());

    run_command_line(&mut app, "pinned");
    assert!(app.conversation.pinned.is_active());
    assert!(!app.conversation.edit_history.is_active());

    run_command_line(&mut app, "edits");
    assert!(app.conversation.edit_history.is_active());
    assert!(!app.conversation.pinned.is_active());
}

// ---- confirming, dismissing, and the status line -------------------

#[test]
fn confirming_a_delete_hands_the_captured_message_over() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('d')));
    app.handle_key(press(KeyCode::Char('d')));

    app.handle_key(press(KeyCode::Char('y')));

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.conversation.confirm, None);
    assert_eq!(
        app.take_action(),
        Some(Action::Delete {
            chat_id: MOCK_CHAT,
            message_ids: vec![10],
        })
    );
}

#[test]
fn cancelling_a_delete_leaves_no_side_effect() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('d')));
    app.handle_key(press(KeyCode::Char('d')));

    app.handle_key(press(KeyCode::Esc));

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.conversation.confirm, None);
    assert_eq!(app.take_action(), None);
}

#[test]
fn the_dismiss_key_clears_a_failed_message() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    let id = app.next_queued_send().expect("the send is queued").temp_id;
    app.fail_send(id, "boom".to_owned());

    app.handle_key(press(KeyCode::Char('D')));

    assert_eq!(app.conversation.conversation.window.len(), 10);
    assert!(app.conversation.conversation.message(id).is_none());
    assert!(app.snapshot_sends().is_empty());
    assert_eq!(
        app.take_action(),
        None,
        "a text dismissal cannot cancel a media upload"
    );
}

/// The row only has room for a short reason; the whole of it is on the
/// status line while the cursor is on the message.
#[test]
fn the_full_reason_a_send_failed_is_on_the_status_line() {
    let mut app = App::mock();
    submit(&mut app, "hi");
    let id = app.next_queued_send().expect("the send is queued").temp_id;

    app.fail_send(id, "flood wait, retry in 42s".to_owned());

    assert_eq!(app.status_text(), "flood wait, retry in 42s");
}

#[test]
fn a_flash_reverts_once_its_time_is_up() {
    let mut app = App::mock();

    app.flash("something went wrong");
    assert_eq!(app.ui.status, "something went wrong");
    assert!(
        !app.expire_status(Instant::now()),
        "the deadline has not passed"
    );
    assert_eq!(app.ui.status, "something went wrong");

    assert!(app.expire_status(Instant::now() + FLASH_FOR));
    assert_eq!(app.ui.status, IDLE_STATUS);
    assert!(!app.expire_status(Instant::now() + FLASH_FOR), "only once");
}

fn run_command_line(app: &mut App, command: &str) {
    app.handle_key(press(KeyCode::Char(':')));
    type_text(app, command);
    app.handle_key(press(KeyCode::Enter));
}

#[test]
fn mute_commands_queue_the_requested_server_change_without_confirmation() {
    for (command, muted) in [("mute", true), ("unmute", false)] {
        let mut app = App::mock();
        let chat_id = app.chats()[app.list.selected_chat].id;

        run_command_line(&mut app, command);

        assert_eq!(app.ui.mode, Mode::Normal);
        assert_eq!(app.take_action(), Some(Action::SetMuted { chat_id, muted }));
        assert_eq!(app.take_action(), None);
        assert!(
            !app.chats()[app.list.selected_chat].muted,
            "RPC result owns the marker"
        );
    }
}

#[test]
fn mute_command_refuses_without_a_client_and_changes_nothing() {
    let mut app = App::mock();
    let chat_id = app.chats()[app.list.selected_chat].id;
    app.session.client_available = false;

    run_command_line(&mut app, "mute");

    assert_eq!(
        app.status_text(),
        "not connected yet — the client is not up"
    );
    assert_eq!(app.take_action(), None);
    assert!(!app.chats()[app.list.selected_chat].muted);
    assert_eq!(app.chats()[app.list.selected_chat].id, chat_id);
}

#[test]
fn accepted_mute_and_unread_mark_use_local_name_in_status() {
    let mut app = App::mock();
    let chat_id = app.chats()[app.list.selected_chat].id;
    app.set_local_name(chat_id, Some("Local name"));

    app.set_muted(chat_id, true);
    assert!(app.chats()[app.list.selected_chat].muted);
    assert_eq!(app.status_text(), "muted Local name");

    app.set_muted(chat_id, false);
    assert!(!app.chats()[app.list.selected_chat].muted);
    assert_eq!(app.status_text(), "unmuted Local name");

    app.set_unread_mark(chat_id, true);
    assert_eq!(app.status_text(), "marked Local name unread");
    app.set_unread_mark(chat_id, false);
    assert_eq!(app.status_text(), "Local name is read");
}

#[test]
fn mark_unread_queues_one_server_change_without_confirmation() {
    let mut app = App::mock();
    app.list.selected_chat = 1;
    let chat_id = app.chats()[1].id;

    run_command_line(&mut app, "mark-unread");

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(
        app.take_action(),
        Some(Action::SetUnreadMark {
            chat_id,
            unread: true
        })
    );
    assert_eq!(app.take_action(), None);
    assert!(
        !app.chats()[1].unread_mark,
        "server acceptance owns the marker"
    );
}

#[test]
fn mark_all_read_queues_one_action_without_confirmation() {
    let mut app = App::mock();

    run_command_line(&mut app, "mark-all-read");

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.take_action(), Some(Action::MarkAllRead));
    assert_eq!(app.take_action(), None);
}

#[test]
fn mark_all_read_refuses_without_a_client() {
    let mut app = App::mock();
    app.session.client_available = false;

    run_command_line(&mut app, "mark-all-read");

    assert_eq!(
        app.status_text(),
        "not connected yet — the client is not up"
    );
    assert_eq!(app.take_action(), None);
    assert_eq!(app.ui.mode, Mode::Normal);
}

#[test]
fn mark_unread_refuses_without_a_client_and_on_the_open_conversation() {
    let mut app = App::mock();
    app.list.selected_chat = 1;
    app.session.client_available = false;

    run_command_line(&mut app, "mark-unread");

    assert_eq!(
        app.status_text(),
        "not connected yet — the client is not up"
    );
    assert_eq!(app.take_action(), None);
    assert!(!app.chats()[1].unread_mark);

    app.session.client_available = true;
    app.list.selected_chat = 0;
    run_command_line(&mut app, "mark-unread");

    assert_eq!(
        app.status_text(),
        "that conversation is open; marking it unread would be undone at once"
    );
    assert_eq!(app.take_action(), None);
    assert!(!app.chats()[0].unread_mark);
}

#[test]
fn accepted_manual_mark_updates_the_row_and_status() {
    let mut app = App::mock();
    let chat_id = app.chats()[0].id;
    let title = app.chats()[0].title.clone();

    app.set_unread_mark(chat_id, true);

    assert!(app.chats()[0].unread_mark);
    assert_eq!(app.status_text(), format!("marked {title} unread"));
}

// ---- the profile panel ------------------------------------------------

/// The profile, opened from a mock application.
fn profile() -> App {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('S')));
    app
}

#[test]
fn settings_command_opens_the_profile() {
    let mut app = App::mock();
    run_command_line(&mut app, "settings");

    assert_eq!(app.ui.pane, Pane::Profile(ProfileId::SelfAccount));
}

#[test]
fn update_offer_defaults_to_later_and_answers_only_after_confirmation() {
    let mut app = App::mock();
    app.ui.update.available("0.8.0", "0.9.0");

    run_command_line(&mut app, "update");
    assert!(app.ui.update.is_open());
    assert!(app.take_action().is_none());
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(
        app.take_action(),
        Some(Action::Update(crate::state::update::Action::Later {
            available: "0.9.0".to_owned(),
        }))
    );

    run_command_line(&mut app, "update");
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(
        app.take_action(),
        Some(Action::Update(crate::state::update::Action::Apply {
            available: "0.9.0".to_owned(),
        }))
    );

    run_command_line(&mut app, "update");
    app.handle_key(press(KeyCode::Char('q')));
    assert!(!app.ui.should_quit);
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.take_action(),
        Some(Action::Update(crate::state::update::Action::Later {
            available: "0.9.0".to_owned(),
        }))
    );
}

#[test]
fn update_offer_h_and_l_select_the_button_in_that_direction() {
    use crate::state::update::Action as UpdateAction;

    fn offer_open(installed: &str, available: &str) -> App {
        let mut app = App::mock();
        app.ui.update.available(installed, available);
        assert!(app.ui.update.open());
        app
    }
    fn failed_offer(installed: &str, available: &str) -> App {
        let mut app = App::mock();
        app.ui.update.available(installed, available);
        assert!(app.update_begin_apply(available));
        app.update_failed("download failed; nothing was installed.".to_owned());
        app
    }
    fn installed_offer(installed: &str, available: &str) -> App {
        let mut app = App::mock();
        app.ui.update.available(installed, available);
        assert!(app.update_begin_apply(available));
        app.update_installed(available);
        app
    }
    let available = "0.9.0";

    // Available: left [ Update ] applies, right [ Later ] postpones.
    for (key, expected) in [
        (
            KeyCode::Char('h'),
            UpdateAction::Apply {
                available: available.to_owned(),
            },
        ),
        (
            KeyCode::Char('l'),
            UpdateAction::Later {
                available: available.to_owned(),
            },
        ),
    ] {
        let mut app = offer_open("0.8.0", available);
        app.handle_key(press(key));
        app.handle_key(press(KeyCode::Enter));
        assert_eq!(app.take_action(), Some(Action::Update(expected)));
    }

    // Failed: left [ Update ] retries, right [ Later ] closes.
    for (key, expected) in [
        (
            KeyCode::Char('h'),
            UpdateAction::Apply {
                available: available.to_owned(),
            },
        ),
        (
            KeyCode::Char('l'),
            UpdateAction::Later {
                available: available.to_owned(),
            },
        ),
    ] {
        let mut app = failed_offer("0.8.0", available);
        app.handle_key(press(key));
        app.handle_key(press(KeyCode::Enter));
        assert_eq!(app.take_action(), Some(Action::Update(expected)));
    }

    // Installed: left [ Restart ] asks to restart, right [ Later ] dismisses.
    for (key, expected) in [
        (KeyCode::Char('h'), UpdateAction::Restart),
        (KeyCode::Char('l'), UpdateAction::InstalledLater),
    ] {
        let mut app = installed_offer("0.8.0", available);
        app.handle_key(press(key));
        app.handle_key(press(KeyCode::Enter));
        assert_eq!(app.take_action(), Some(Action::Update(expected)));
    }
}

#[test]
fn update_progress_uses_design_stages_and_enter_or_escape_cancels() {
    let mut app = App::mock();
    app.ui.update.available("0.8.0", "0.9.0");
    assert!(app.update_begin_apply("0.9.0"));
    for (progress, word) in [
        (crate::state::update::Progress::Downloading, "downloading"),
        (crate::state::update::Progress::Verifying, "verifying"),
        (crate::state::update::Progress::Extracting, "installing"),
        (crate::state::update::Progress::Checking, "installing"),
    ] {
        app.update_progress(progress);
        assert!(frame_rows(&app).iter().any(|row| row.contains(word)));
    }
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(
        app.take_action(),
        Some(Action::Update(crate::state::update::Action::Cancel))
    );
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.take_action(),
        Some(Action::Update(crate::state::update::Action::Cancel))
    );
}

#[test]
fn update_failure_keeps_indicator_and_offer_can_retry_or_close() {
    let mut app = App::mock();
    app.ui.update.available("0.8.0", "0.9.0");
    assert!(app.update_begin_apply("0.9.0"));
    app.update_failed("download failed; nothing was installed.".to_owned());
    assert_eq!(app.ui.update.indicator_version(), Some("0.9.0"));
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.take_action(),
        Some(Action::Update(crate::state::update::Action::Later {
            available: "0.9.0".to_owned()
        }))
    );
    assert_eq!(app.ui.update.indicator_version(), Some("0.9.0"));
}

#[test]
fn installed_update_drops_indicator_and_restart_uses_confirm_prompt() {
    let mut app = App::mock();
    app.ui.update.available("0.8.0", "0.9.0");
    assert!(app.update_begin_apply("0.9.0"));
    app.update_installed("0.9.0");
    assert_eq!(app.ui.update.indicator_version(), None);
    let rows = frame_rows(&app);
    assert!(
        rows.iter()
            .any(|row| row.contains("televim 0.9.0 is installed."))
    );
    assert!(rows.iter().any(|row| row.contains("[ Restart ]")));
    app.ui
        .update
        .move_choice(crate::state::update::Choice::Update);
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(
        app.take_action(),
        Some(Action::Update(crate::state::update::Action::Restart))
    );
    app.confirm_update_restart();
    assert_eq!(app.status_text(), RESTART_PROMPT);
    app.handle_key(press(KeyCode::Char('n')));
    assert!(!app.ui.should_quit);
    assert_eq!(app.ui.mode, Mode::Normal);

    app.confirm_update_restart();
    app.handle_key(press(KeyCode::Esc));
    assert!(!app.ui.should_quit);
    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.conversation.confirm, None);

    app.confirm_update_restart();
    app.handle_key(press(KeyCode::Char('y')));
    assert!(app.ui.should_quit);

    let mut later = App::mock();
    later.ui.update.available("0.8.0", "0.9.0");
    assert!(later.update_begin_apply("0.9.0"));
    later.update_installed("0.9.0");
    later.handle_key(press(KeyCode::Enter));
    assert_eq!(
        later.take_action(),
        Some(Action::Update(crate::state::update::Action::InstalledLater))
    );
    assert!(!later.ui.update.is_open());
    assert_eq!(later.ui.update.indicator_version(), None);
}

#[test]
fn update_offer_idle_gate_keeps_draft_and_indicator_on_input_border() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "keep this draft");
    let draft = app.input.line.text().to_owned();
    assert!(!app.accept_update("0.8.0", "0.9.0", true));
    assert_eq!(app.input.line.text(), draft);

    let rows = frame_rows(&app);
    assert!(rows[22].contains("televim 0.9.0 available — :update"));
    assert_eq!(frame_buffer(&app)[(79, 22)].symbol(), "┘");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));
    run_command_line(&mut app, "update");
    assert!(app.ui.update.is_open());
    assert_eq!(app.open_draft_text(), draft);
}

/// A `:` line is a command line, not a message, so it is not a buffer and
/// never opens a shortcode completion — which is why the catalog cannot
/// intercept `Enter` here. The test is here because that is the reason, and
/// a reason nobody has checked is a reason that stops being true.
#[test]
fn a_command_line_never_completes_a_shortcode() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char(':')));
    type_text(&mut app, "sett");

    assert!(
        app.completion().is_none(),
        "a `:shortcode` is a message's, and this line is a command's"
    );
}

#[test]
fn the_profile_opens_from_the_chat_list_too() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('h')));
    assert_eq!(app.ui.focus, Focus::ChatList);

    app.handle_key(press(KeyCode::Char('S')));
    assert_eq!(app.ui.pane, Pane::Profile(ProfileId::SelfAccount));
    assert_eq!(app.ui.focus, Focus::Conversation);
}

/// The hint row is the one thing that says which keys the panel answers, and
/// naming the conversation's would tell the reader they are wrong.
#[test]
fn the_profile_has_its_own_hint() {
    let mut app = App::mock();
    assert!(
        app.status_text().contains("i:ins"),
        "the conversation's row"
    );

    app.handle_key(press(KeyCode::Char('S')));
    let hint = app.status_text();
    assert!(hint.contains("j/k: row"), "{hint}");
    assert!(!hint.contains("i:ins"), "the conversation's keys: {hint}");
}

/// `d` on a row with nothing to do must change nothing at all: no mode, no
/// prompt, and nothing handed to the caller to put on the wire. A key that
/// quietly armed the conversation's delete would make the *next* `d`,
/// wherever the reader had been by then, a deletion.
#[test]
fn a_profile_row_with_nothing_to_do_changes_nothing() {
    let mut app = profile();
    assert!(app.on_card_row("name"));

    app.handle_key(press(KeyCode::Char('d')));

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.conversation.confirm, None);
    assert!(app.take_action().is_none(), "nothing was queued");
}

/// The same for the row that does have something to do: it confirms, and what
/// it queues is not a deletion. A card is a place to read, and the only thing
/// `d` can destroy from one is the reader's own session — which is what the
/// confirmation is asking about.
#[test]
fn a_profile_row_never_queues_a_deletion() {
    let mut app = profile();
    while !app.on_card_row(crate::card::LOGOUT) {
        app.handle_key(press(KeyCode::Char('j')));
    }

    app.handle_key(press(KeyCode::Char('d')));
    assert_eq!(app.conversation.confirm, Some(ConfirmKind::Logout));

    app.handle_key(press(KeyCode::Char('y')));
    assert!(
        !matches!(app.take_action(), Some(Action::Delete { .. })),
        "a card destroys no messages"
    );
}

/// The keys walk the rows the panel is drawing.
///
/// There used to be a second enumeration of the card's rows — a bare enum the
/// keys asked instead of the panel — and the two agreed only because both were
/// built from the same field. The failure was never a crash: it was a key that
/// acted on a row the panel was not showing, or a row nothing could reach.
/// Walking the card and comparing the two lists is the assertion that catches
/// it, and the reason this test walks by `j` rather than by index: an index
/// would match even if the two lists were ordered differently.
#[test]
fn the_keys_walk_the_rows_the_panel_is_drawing() {
    let mut app = profile();
    let drawn: Vec<&'static str> = crate::card::rows(&app)
        .iter()
        .map(|row| row.label)
        .collect();
    assert!(drawn.len() > 2, "the mock account has rows: {drawn:?}");

    let mut walked = Vec::new();
    for _ in 0..drawn.len() {
        walked.push(crate::card::rows(&app)[app.profile_cursor()].label);
        app.handle_key(press(KeyCode::Char('j')));
    }

    assert_eq!(
        walked, drawn,
        "`j` walked a different list than the panel drew"
    );
}

/// Two cursors, one type. With one value shared, the conversation's total —
/// the window's length — would size the profile's highlight too, and the
/// profile's row count would stand in for it. Neither test fails on its own:
/// each one only sees its own half move.
#[test]
fn the_profile_and_the_conversation_cursors_are_independent() {
    let mut app = profile();
    let in_the_conversation = app.conversation.vim.cursor();
    for _ in 0..3 {
        app.handle_key(press(KeyCode::Char('j')));
    }
    assert!(app.profile_cursor() > 0, "the card's highlight moved");
    assert_eq!(
        app.conversation.vim.cursor(),
        in_the_conversation,
        "and the conversation's did not"
    );

    // `Esc` out and `k` on the conversation: `k` rather than `j`, because the
    // mock conversation opens pinned to its newest message and `j` there is
    // the clamp rather than the motion.
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Char('k')));
    assert!(
        app.conversation.vim.cursor() < in_the_conversation,
        "the conversation's highlight moves on its own"
    );
}

/// Leaving a pane is one rule, and `Tab` is one of the keys that does it: the
/// card is not a stack, so the conversation is what comes back.
///
/// `Esc` and `l` no longer both leave, and that is the design: `h`/`l` are an
/// inline motion now, so a card is a column of values with no column to the
/// right of the last one, and `l` at the end of a value has nowhere to go. The
/// way out is `Esc`, and `h` at the *start* of a value — the two edges, each
/// key doing the one thing its own edge allows.
#[test]
fn every_way_out_of_the_card_lands_on_the_conversation() {
    // `Esc` with nothing selected: one press leaves.
    let mut app = profile();
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(app.ui.pane, Pane::Conversation, "Esc closes the card");

    // `l` at the end of a value is not a way out, because it is a motion with
    // nowhere to go and saying otherwise would teach a key to lie.
    let mut app = profile();
    while app.card_caret() < 3 {
        app.handle_key(press(KeyCode::Char('l')));
    }
    app.handle_key(press(KeyCode::Char('l')));
    assert!(
        app.ui.pane.is_profile(),
        "l past the end of a value is a motion, not a way out"
    );

    // `h` at the start of a value is the way back, and the way back is the
    // conversation. The chat list is `Ctrl-w h`, because `h` is a motion here
    // and a key that is a motion in one place and a pane in the next is a key
    // a reader has to learn twice.
    let mut app = profile();
    app.handle_key(press(KeyCode::Char('h')));
    assert_eq!(app.ui.pane, Pane::Conversation, "h at the start goes back");

    let mut app = profile();
    app.handle_key(press_ctrl('w'));
    app.handle_key(press(KeyCode::Char('h')));
    assert_eq!(app.ui.focus, Focus::ChatList, "Ctrl-w h is the chat list");

    // Nothing is drawn to the right of a card, so `Ctrl-w l` has nowhere to
    // go and says so rather than doing nothing.
    let mut app = profile();
    app.handle_key(press_ctrl('w'));
    app.handle_key(press(KeyCode::Char('l')));
    assert!(
        app.ui.pane.is_profile(),
        "the card stays, and the reason is on show"
    );

    let mut app = profile();
    app.handle_key(press(KeyCode::Tab));
    assert_eq!(app.ui.pane, Pane::Conversation, "Tab walks the panes");
    assert_eq!(app.ui.focus, Focus::Input);
}

/// `Esc` is a ladder and not a switch: a selection, then the card, then out.
/// Four presses from a selection on a second row, with no special case
/// anywhere in it.
#[test]
fn escape_on_a_card_is_a_ladder_and_not_a_switch() {
    let mut app = profile();
    app.handle_key(press(KeyCode::Char('j')));
    app.handle_key(press(KeyCode::Char('v')));
    app.handle_key(press(KeyCode::Char('j')));
    assert!(
        app.card_selection().is_some(),
        "a selection across two rows"
    );

    // One press drops the selection and keeps the card.
    app.handle_key(press(KeyCode::Esc));
    assert!(app.card_selection().is_none(), "the selection went");
    assert!(app.ui.pane.is_profile(), "and the card stayed");

    // The next press leaves.
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(app.ui.pane, Pane::Conversation, "and the next one leaves");
}

/// A key the panel does not answer is the conversation's, and taking it is
/// what stops a reader who pressed `i` by reflex from pressing it twice.
#[test]
fn a_conversation_key_from_the_profile_does_its_own_thing() {
    let mut app = profile();
    app.handle_key(press(KeyCode::Char('i')));

    assert_eq!(app.ui.pane, Pane::Conversation);
    assert_eq!(app.ui.focus, Focus::Input, "and the line is open");
}

#[test]
fn add_account_asks_for_a_second_sign_in() {
    let mut app = profile();
    while !app.on_card_row(crate::card::ADD_ACCOUNT) {
        app.handle_key(press(KeyCode::Char('j')));
    }
    app.handle_key(press(KeyCode::Char('d')));

    assert_eq!(app.take_action(), Some(Action::AddAccount));
}

/// Moves the card's highlight onto the picker row carrying `id`.
fn card_row_for_account(app: &mut App, id: i64) {
    let total = crate::card::rows(app).len();
    for _ in 0..total {
        if crate::card::rows(app)[app.profile_cursor()].account_id == Some(id) {
            return;
        }
        app.handle_key(press(KeyCode::Char('j')));
    }
    panic!("no row carries account {id}");
}

/// `d` names the account the row carries, not the row next to it: with two
/// inactive rows below the active one, a by-position switch would pick the
/// first of them.
#[test]
fn d_on_a_switch_row_switches_to_that_rows_account() {
    let mut app = profile();
    app.set_known_accounts(vec![
        KnownAccount {
            id: 7,
            label: "+44 7700 900142".to_owned(),
            active: true,
        },
        KnownAccount {
            id: 8,
            label: "account 8".to_owned(),
            active: false,
        },
        KnownAccount {
            id: 9,
            label: "account 9".to_owned(),
            active: false,
        },
    ]);
    card_row_for_account(&mut app, 9);

    app.handle_key(press(KeyCode::Char('d')));

    assert_eq!(
        app.take_action(),
        Some(Action::SwitchAccount { id: 9 }),
        "the pressed row's id, not the row beside it"
    );
}

/// A switch is reversible and destroys nothing, so the row that is already the
/// signed-in account asks nothing and only says which one it is.
#[test]
fn d_on_the_active_row_says_so_and_asks_nothing() {
    let mut app = profile();
    app.set_known_accounts(vec![
        KnownAccount {
            id: 7,
            label: "+44 7700 900142".to_owned(),
            active: true,
        },
        KnownAccount {
            id: 8,
            label: "account 8".to_owned(),
            active: false,
        },
    ]);
    card_row_for_account(&mut app, 7);

    app.handle_key(press(KeyCode::Char('d')));

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(
        app.status_text(),
        "already signed in as +44 7700 900142",
        "it names the row that was pressed"
    );
    assert!(app.take_action().is_none(), "and asks for nothing");
}

/// The command and the row are the same ask: a second sign-in, with the account
/// already signed in left where it is and nothing to confirm.
#[test]
fn the_add_account_command_asks_for_a_second_sign_in() {
    let mut app = profile();
    run_command_line(&mut app, "add-account");

    assert_eq!(app.take_action(), Some(Action::AddAccount));
}

/// A `logout` row that flashed a refusal instead of confirming would have
/// taught the reader the wrong thing about a key that throws away the only
/// secret this program holds.
#[test]
fn logout_confirms_before_anything_is_asked_for() {
    let mut app = profile();
    while !app.on_card_row(crate::card::LOGOUT) {
        app.handle_key(press(KeyCode::Char('j')));
    }
    app.handle_key(press(KeyCode::Char('d')));

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.conversation.confirm, Some(ConfirmKind::Logout));
    assert_eq!(app.status_text(), LOGOUT_PROMPT);
    assert_eq!(app.take_action(), None, "nothing is asked for yet");

    app.handle_key(press(KeyCode::Char('y')));
    assert_eq!(
        app.take_action(),
        Some(Action::Logout),
        "`y` asks for the sign-out"
    );
    assert_eq!(app.conversation.confirm, None);
    assert_eq!(app.ui.mode, Mode::Normal);
}

/// `n` and `Esc` are the other half of a confirmation, and here they mean
/// *do not*: the session this program holds is the reader's, and declining is
/// not a step towards doing it.
#[test]
fn declining_a_sign_out_asks_for_nothing() {
    for answer in [KeyCode::Char('n'), KeyCode::Esc] {
        let mut app = profile();
        while !app.on_card_row(crate::card::LOGOUT) {
            app.handle_key(press(KeyCode::Char('j')));
        }
        app.handle_key(press(KeyCode::Char('d')));
        assert_eq!(app.conversation.confirm, Some(ConfirmKind::Logout));

        app.handle_key(press(answer));

        assert_eq!(
            app.conversation.confirm, None,
            "{answer:?} drops the question"
        );
        assert_eq!(app.ui.mode, Mode::Normal);
        assert_eq!(app.take_action(), None, "{answer:?} asks for nothing");
    }
}

/// The rows that exist are the ones the account has something to say about.
#[test]
fn a_row_exists_only_when_the_account_says_something() {
    let mut app = App::mock();
    app.set_account(Ok(Account {
        username: None,
        phone: None,
        birthday: None,
        bio: None,
        ..mock_account()
    }));
    app.handle_key(press(KeyCode::Char('S')));

    let rows = crate::card::rows(&app);
    assert!(!rows.iter().any(|row| row.label == "bio"));
    assert!(!rows.iter().any(|row| row.label == "birthday"));
    assert!(rows.iter().any(|row| row.label == "name"));
    assert_eq!(
        rows.last().map(|row| row.label),
        Some(crate::card::LOGOUT),
        "the actions are last"
    );
    // The highlight counts the rows that exist, not the ones that would: six
    // rows here, and the two that are missing leave no gap for `j` to land in.
    assert_eq!(rows.len(), 6);
    assert!(app.on_card_row("name"));
}

#[test]
fn chat_command_selects_the_matching_chat() {
    let mut app = App::mock();
    run_command_line(&mut app, "chat 2");

    let expected = app
        .chats()
        .iter()
        .position(|c| c.id == 2)
        .expect("chat 2 is part of the mock data");
    assert_eq!(app.list.selected_chat, expected);
    assert_eq!(
        app.conversation.conversation.window.chat_id, 2,
        "the panel follows the chat list"
    );
}

/// Both halves of the `chat <id>` guard must hold: a malformed id and a
/// well-formed-but-unknown id must both leave the selection untouched.
#[test]
fn chat_command_ignores_unparseable_or_unknown_ids() {
    let mut app = App::mock();
    let before = app.list.selected_chat;

    run_command_line(&mut app, "chat not-a-number");
    assert_eq!(app.list.selected_chat, before);

    run_command_line(&mut app, "chat 999");
    assert_eq!(app.list.selected_chat, before);
}

#[test]
fn select_chat_by_id_opens_the_matching_chat_and_says_so() {
    let mut app = App::mock();

    assert!(app.select_chat_by_id(3));

    let expected = app
        .chats()
        .iter()
        .position(|c| c.id == 3)
        .expect("chat 3 is part of the mock data");
    assert_eq!(app.list.selected_chat, expected);
    assert_eq!(
        app.conversation.conversation.window.chat_id, 3,
        "the panel follows the chat list"
    );
}

/// The `:chat` half of the contract: an unknown id reports `false` and
/// leaves the screen as it was — saying where the reader landed instead is
/// the launch selection's job, not this one's.
#[test]
fn select_chat_by_id_leaves_an_unknown_id_where_the_reader_was() {
    let mut app = App::mock();
    let before = app.list.selected_chat;

    assert!(!app.select_chat_by_id(999));

    assert_eq!(app.list.selected_chat, before);
    assert_eq!(
        app.conversation.conversation.window.chat_id, MOCK_CHAT,
        "still the conversation that was open"
    );
}

/// The pending `--chat` id applies once: taken when the list lands, and
/// gone afterwards so a later refresh keeps the reader where they are.
#[test]
fn the_pending_initial_chat_is_taken_once() {
    let mut app = App::mock();

    assert_eq!(app.take_initial_chat(), None, "nothing pending at first");

    app.set_initial_chat(2);
    assert_eq!(app.take_initial_chat(), Some(2));
    assert_eq!(
        app.take_initial_chat(),
        None,
        "a second list lands with nothing to apply"
    );
}

#[test]
fn unknown_command_sets_the_status_line() {
    let mut app = App::mock();
    run_command_line(&mut app, "frobnicate");

    assert!(app.ui.status.contains("unknown command"));
    assert_eq!(app.ui.mode, Mode::Normal);
}

/// `:retry` asks for the client again and takes the `offline:` line down with
/// it: the sentence left up would be a failure that has just been acted on.
#[test]
fn retry_command_asks_for_the_client_again() {
    let mut app = App::mock();
    app.ui.status = "offline: connection reset".to_owned();

    run_command_line(&mut app, "retry");

    assert!(
        app.take_retry_request(),
        "the request is what the network side acts on"
    );
    assert_ne!(app.ui.status, IDLE_STATUS, "got {:?}", app.ui.status);
    assert!(
        !app.ui.status.contains("offline:"),
        "the failure it answers must not still be up: {:?}",
        app.ui.status
    );
}

#[test]
fn retry_command_requeues_failed_text_without_rebuilding_a_healthy_client() {
    let mut app = App::mock();
    app.set_connection(ConnectionState::Connected);
    submit(&mut app, "retry me");
    let send = app.next_queued_send().expect("queued text");
    assert!(app.settle_send_failure(send.chat_id, send.temp_id, "offline".to_owned()));
    assert!(app.next_queued_send().is_none());

    run_command_line(&mut app, "retry");

    assert!(!app.take_retry_request());
    let queued = app.next_queued_send().expect("failed text requeued");
    assert_eq!(queued.temp_id, send.temp_id);
    assert!(queued.failure.is_none());
    assert!(!queued.sending);
    assert_eq!(
        app.conversation
            .conversation
            .message(send.temp_id)
            .expect("placeholder")
            .status,
        MessageStatus::Sending
    );
    assert_eq!(app.conversation.conversation.failure(send.temp_id), None);
    assert_eq!(app.ui.status, "retrying 1 send");
    assert!(app.expire_status(Instant::now() + FLASH_FOR));
    assert!(!app.is_sending());
}

#[test]
fn retry_command_requeues_failed_text_and_requests_bringup_while_offline() {
    let mut app = App::mock();
    app.set_connection(ConnectionState::Offline);
    submit(&mut app, "retry me");
    let send = app.next_queued_send().expect("queued text");
    assert!(app.settle_send_failure(send.chat_id, send.temp_id, "offline".to_owned()));

    run_command_line(&mut app, "retry");

    assert!(app.take_retry_request());
    assert!(
        app.next_queued_send()
            .expect("requeued text")
            .failure
            .is_none()
    );
    assert_eq!(app.ui.status, "reconnecting");
    assert!(!app.is_sending());
}

#[test]
fn retry_requeues_failed_text_across_chats_in_insertion_order() {
    let mut app = App::mock();
    app.enqueue_send(MOCK_CHAT + 1, -1, "other chat first".to_owned(), None);
    app.enqueue_send(MOCK_CHAT, -1, "open chat second".to_owned(), None);
    assert!(app.settle_send_failure(MOCK_CHAT, -1, "failed first".to_owned()));
    assert!(app.settle_send_failure(MOCK_CHAT + 1, -1, "failed second".to_owned()));

    assert_eq!(app.retry_failed_sends(), 2);

    let first = app.next_queued_send().expect("first failed entry");
    assert_eq!(first.chat_id, MOCK_CHAT + 1);
    app.mark_send_sending(first.chat_id, first.temp_id);
    assert_eq!(
        app.next_queued_send().expect("next failed entry").chat_id,
        MOCK_CHAT
    );
    assert_eq!(app.retry_failed_sends(), 0);
}

#[test]
fn retry_command_restores_a_trimmed_failed_row() {
    let mut app = App::mock();
    app.set_connection(ConnectionState::Connected);
    app.install_sends(
        (1..=9)
            .map(|number| crate::OutboxSend {
                chat_id: MOCK_CHAT,
                temp_id: -number,
                text: format!("failed {number}"),
                reply_to: None,
                failure: Some("offline".to_owned()),
                sending: false,
            })
            .collect(),
    );
    assert!(app.conversation.conversation.message(-1).is_none());
    let cursor = app.conversation.vim.cursor();
    let following = app.conversation.conversation.auto_follow();

    run_command_line(&mut app, "retry");

    assert_eq!(
        app.conversation
            .conversation
            .message(-1)
            .expect("trimmed row restored")
            .status,
        MessageStatus::Sending
    );
    assert!(
        app.snapshot_sends()
            .iter()
            .all(|send| send.failure.is_none() && !send.sending)
    );
    assert_eq!(app.snapshot_sends().len(), 9);
    assert_eq!(app.ui.status, "retrying 9 sends");
    assert!(!app.take_retry_request());
    assert_eq!(app.conversation.vim.cursor(), cursor);
    assert_eq!(app.conversation.conversation.auto_follow(), following);
}

#[test]
fn reconnect_command_asks_for_a_fresh_connection_once() {
    let mut app = App::mock();

    run_command_line(&mut app, "reconnect");
    run_command_line(&mut app, "reconnect");

    assert_eq!(app.ui.status, "reconnecting");
    assert!(app.take_reconnect_command());
    assert!(!app.take_reconnect_command(), "taken once, not stacked");
    assert!(!app.take_retry_request(), "reconnect is not a retry");
}

/// One slot rather than a queue: a request taken is a request being carried out,
/// so the pass after the one that took it finds nothing. What stops a *second*
/// bring-up is not this slot — pressing `:retry` twice before either is taken
/// is still one request — but the network side's own in-flight guard.
#[test]
fn a_retry_request_is_spent_once_taken() {
    let mut app = App::mock();

    run_command_line(&mut app, "retry");
    assert!(app.take_retry_request(), "the command records the request");
    assert!(!app.take_retry_request(), "and taking it spends it");
}

/// Not a flash: a bring-up does not pass on its own, it ends in an event that
/// brings its own sentence — so this one must not expire back to idle while
/// the client is still being built.
#[test]
fn a_retry_outlives_a_transient_status() {
    let mut app = App::mock();
    run_command_line(&mut app, "retry");

    assert!(
        !app.expire_status(Instant::now() + FLASH_FOR),
        "got {:?}",
        app.ui.status
    );
    assert_ne!(app.ui.status, IDLE_STATUS);
}

/// The flash deadline from before the command goes with it: `:retry`
/// answers the `offline:` line, so a transient timer must not take the
/// persistent sentence down on the next tick.
#[test]
fn retry_command_clears_a_flash_deadline() {
    let mut app = App::mock();
    app.flash("something went wrong");

    run_command_line(&mut app, "retry");

    assert!(app.ui.status_until.is_none(), "got {:?}", app.ui.status);
    assert!(
        !app.expire_status(Instant::now() + FLASH_FOR),
        "got {:?}",
        app.ui.status
    );
    assert_eq!(app.ui.status, "reconnecting");
}

/// A feed retry sentence lives at the persistent rank: above the hint, so
/// the reader sees the wait — and never above a confirmation, which is the
/// question that cannot wait.
#[test]
fn a_feed_retry_sentence_sits_at_the_persistent_rank() {
    let mut app = App::mock();
    app.ui.status = "the update feed failed (telegram returned rpc error 420 FLOOD_WAIT); \
        retrying in 31s (attempt 1/3)"
        .to_owned();

    assert_eq!(app.status_text(), app.ui.status);

    key(&mut app, 'q');

    assert_eq!(app.status_text(), QUIT_PROMPT);
}

fn run_search_line(app: &mut App, query: &str) {
    app.handle_key(press(KeyCode::Char('/')));
    type_text(app, query);
    app.handle_key(press(KeyCode::Enter));
}

#[test]
fn search_finds_matches_in_the_open_conversation() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");

    assert_eq!(app.search_query(), Some("benchmarks"));
    assert_eq!(
        app.conversation.vim.cursor(),
        6,
        "the cursor lands on the only match, at its index in the window"
    );
    assert!(
        !app.conversation.conversation.auto_follow(),
        "the reader moved off the end"
    );
}

/// The local pass is provisional: it can only see what is loaded, so the
/// label says so and a request is queued for the authoritative answer.
#[test]
fn a_search_is_provisional_until_the_server_answers() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");

    assert_eq!(
        app.search().label(),
        "/benchmarks — 1 loaded — searching…",
        "a count from the loaded window is not an answer"
    );
    assert_eq!(
        app.take_action(),
        Some(Action::Search {
            chat_id: MOCK_CHAT,
            query: "benchmarks".to_owned(),
        }),
        "so the server is asked"
    );
}

/// A conversation the window holds in full cannot be searched better, so no
/// round trip is spent asking.
#[test]
fn a_search_over_a_complete_window_asks_nothing() {
    let mut app = App::mock();
    app.exhaust(FetchDirection::Older);
    app.exhaust(FetchDirection::Newer);

    run_search_line(&mut app, "benchmarks");

    assert_eq!(app.take_action(), None, "there is nobody to ask");
    assert_eq!(
        app.search().label(),
        "/benchmarks — 1 loaded",
        "and the local list stands as the answer"
    );
}

/// The broad reading of "the window holds everything" is wrong: the cap
/// drops the oldest messages, so both ends being reached says nothing.
#[test]
fn a_window_at_the_cap_is_not_the_whole_conversation() {
    let mut window = ConversationWindow::new(MOCK_CHAT);
    let over = i64::try_from(CONVERSATION_WINDOW).expect("the cap fits an identifier") + 5;
    window.replace((1..=over).map(|id| message(id, "text")).collect::<Vec<_>>());
    window.exhausted_older = true;
    window.exhausted_newer = true;

    assert_eq!(window.len(), CONVERSATION_WINDOW);
    assert!(
        !coordinate::holds_everything(&window),
        "the cap is the only thing that drops messages, and here it did"
    );

    let mut small = ConversationWindow::new(MOCK_CHAT);
    small.replace(page(&[1, 2, 3]));
    small.exhausted_older = true;
    small.exhausted_newer = true;
    assert!(
        coordinate::holds_everything(&small),
        "nothing was ever dropped"
    );
}

#[test]
fn an_empty_query_repeats_the_last_search() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");
    let _ = app.take_action();

    run_search_line(&mut app, "");

    assert_eq!(
        app.search_query(),
        Some("benchmarks"),
        "as in Vim, an empty `/` runs the last search again"
    );
    assert_eq!(
        app.take_action(),
        Some(Action::Search {
            chat_id: MOCK_CHAT,
            query: "benchmarks".to_owned(),
        }),
        "and asks again, because the answer may have changed"
    );
}

/// The regression the bounded queue exists for: a search made inside the
/// tick a send was made in must not replace the send.
#[test]
fn sending_and_searching_in_one_tick_both_happen() {
    let mut app = App::mock();

    submit(&mut app, "ping");
    run_search_line(&mut app, "benchmarks");

    assert_eq!(
        app.next_queued_send().expect("the send is queued").text,
        "ping"
    );
    assert!(matches!(app.take_action(), Some(Action::Search { .. })));
    assert_eq!(app.take_action(), None);
}

#[test]
fn an_empty_query_with_nothing_to_repeat_says_so() {
    let mut app = App::mock();

    run_search_line(&mut app, "");

    assert!(!app.search().is_active());
    assert!(
        app.ui.status.contains("no previous search"),
        "a key that does nothing reads as a hang: {:?}",
        app.ui.status
    );
}

#[test]
fn n_with_no_search_says_so() {
    let mut app = App::mock();
    let before = reading(&app);

    app.handle_key(press(KeyCode::Char('n')));

    assert_eq!(reading(&app), before, "nothing moves");
    assert!(
        app.ui.status.contains("no previous search"),
        "and the key explains itself: {:?}",
        app.ui.status
    );
}

#[test]
fn opening_another_conversation_clears_the_search() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");
    assert!(app.search().is_active());

    app.select_chat(1);

    assert!(
        !app.search().is_active(),
        "a match is a place in the conversation that was open"
    );
    assert_eq!(app.search_query(), None);
}

/// The label is state, not a flash: a transient status must not outrank it,
/// and its expiry must not take it away.
#[test]
fn the_search_label_outlives_a_transient_status() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");

    app.flash("something that passes");

    assert!(
        app.status_text().contains("/benchmarks"),
        "the search line is not replaced by a passing message: {:?}",
        app.status_text()
    );

    app.expire_status(Instant::now() + FLASH_FOR);

    assert_eq!(app.ui.status, IDLE_STATUS, "the flash did expire");
    assert!(
        app.status_text().contains("/benchmarks"),
        "and the search line is still there: {:?}",
        app.status_text()
    );
}

#[test]
fn wrapping_the_walk_is_announced_and_loops_within_the_page() {
    let mut app = App::mock();
    // `the` starts a word — or a word beginning with it, like `then` — in
    // six of the sample messages.
    run_search_line(&mut app, "the");
    for _ in 0..5 {
        app.handle_key(press(KeyCode::Char('n')));
    }
    assert_eq!(reading(&app), Some(10), "the newest match");
    assert!(
        !app.search().label().contains("hit"),
        "a step that did not wrap says nothing"
    );

    app.handle_key(press(KeyCode::Char('n')));

    assert_eq!(reading(&app), Some(1), "the walk loops within the page");
    assert!(
        app.search()
            .label()
            .contains("search hit BOTTOM, continuing at TOP"),
        "and says so: {}",
        app.search().label()
    );
}

#[test]
fn a_result_for_a_replaced_query_changes_nothing() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");
    run_search_line(&mut app, "slides");
    let before = app.search().ids().to_vec();
    assert_eq!(before, vec![6], "the second search stands");

    assert!(
        !app.apply_searched(MOCK_CHAT, "benchmarks", vec![7], 1),
        "an answer for the query the reader has left must not land"
    );

    assert_eq!(app.search().ids().to_vec(), before);
    assert_eq!(app.search_query(), Some("slides"));
}

#[test]
fn a_result_for_another_conversation_changes_nothing() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");

    assert!(!app.apply_searched(MOCK_CHAT + 1, "benchmarks", vec![7], 1));

    assert_eq!(
        app.search().source(),
        domain::search::SearchSource::Local,
        "the local list is what is still on screen"
    );
}

/// The server's answer replaces the local one rather than being merged with
/// it, and the cursor moves with it.
#[test]
fn a_server_result_replaces_the_local_matches() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");
    assert_eq!(reading(&app), Some(7));

    assert!(app.apply_searched(MOCK_CHAT, "benchmarks", vec![3, 7], 1_000));

    assert_eq!(app.search().source(), domain::search::SearchSource::Server);
    assert_eq!(app.search().total(), 1_000);
    assert_eq!(app.search().ids().to_vec(), vec![3, 7]);
    assert_eq!(
        reading(&app),
        Some(7),
        "the cursor was on a match the server confirmed, so it stays"
    );
}

// ---- where the reader is -------------------------------------------

#[test]
fn opening_a_conversation_starts_pinned_to_the_newest_message() {
    let app = App::mock();

    assert!(app.conversation.conversation.auto_follow());
    assert_eq!(reading(&app), Some(10));
}

#[test]
fn stepping_up_disengages_following_and_the_end_re_engages_it() {
    let mut app = App::mock();

    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9));
    assert!(
        !app.conversation.conversation.auto_follow(),
        "the reader has moved away"
    );

    app.handle_key(press(KeyCode::Char('G')));
    assert_eq!(reading(&app), Some(10));
    assert!(
        app.conversation.conversation.auto_follow(),
        "`G` means the newest message"
    );
}

#[test]
fn a_page_moves_a_screenful_and_the_bottom_re_engages_following() {
    let mut app = App::mock();
    assert_eq!(app.conversation.vim.cursor(), 9);

    app.handle_key(press_ctrl('u'));
    assert_eq!(
        app.conversation.vim.cursor(),
        0,
        "a screenful up from the newest message"
    );
    assert!(!app.conversation.conversation.auto_follow());

    app.handle_key(press_ctrl('d'));
    assert_eq!(app.conversation.vim.cursor(), 9);
    assert!(
        app.conversation.conversation.auto_follow(),
        "back at the newest message"
    );
}

/// The page step is the panel's height, so a taller terminal pages further.
/// Until a frame has been drawn the panel has no measurement, which is why
/// the fallback has to be a sensible size rather than zero.
#[test]
fn a_page_is_as_tall_as_the_panel_was() {
    let mut app = App::mock();
    app.record_rows(4);

    app.handle_key(press_ctrl('u'));
    assert_eq!(
        app.conversation.vim.cursor(),
        5,
        "one panel's worth up from the end"
    );

    app.handle_key(press_ctrl('d'));
    assert_eq!(app.conversation.vim.cursor(), 9);
}

/// A page is a screenful of rows, not a screenful of messages: a message
/// wider than the panel is more than one row, and four rows of one are four
/// rows the reader has moved.
#[test]
fn a_page_moves_by_rows_and_lands_on_a_message() {
    let mut app = App::mock();
    app.record_body(53);
    app.record_rows(4);
    app.apply_latest(vec![
        message(0, "a"),
        Message {
            id: 1,
            text: Cow::Owned("y".repeat(400)),
            ..message(1, "text")
        },
        message(2, "b"),
        message(3, "c"),
    ]);
    go_to_top(&mut app);
    assert_eq!(app.conversation.vim.cursor(), 0);

    app.handle_key(press_ctrl('d'));

    assert_eq!(
        app.conversation.vim.cursor(),
        1,
        "row 4 is inside the message at row 1, which is what the cursor stands on"
    );
}

/// A page steps over rows and lands on a message, so wherever it lands there
/// is a message there: the cursor is what the fetch triggers measure, and a
/// cursor pointing at a row rather than a message is not a thing it can
/// answer.
#[test]
fn a_page_never_leaves_the_cursor_off_a_message() {
    let mut app = App::mock();
    app.record_body(53);
    app.record_rows(4);
    let total = app.conversation.conversation.window.len();
    go_to_top(&mut app);

    for _ in 0..4 {
        app.handle_key(press_ctrl('d'));

        assert!(
            app.row_layout().iter().any(|span| span.kind
                == RowKind::Message {
                    index: app.conversation.vim.cursor()
                }),
            "the layout has a message for the cursor at {}",
            app.conversation.vim.cursor()
        );
    }

    assert_eq!(
        app.conversation.vim.cursor(),
        total - 1,
        "and four pages down of one screenful each is the newest message"
    );
}

/// The first message the panel shows, given a panel `budget` rows tall.
fn shown_from(app: &App, budget: usize) -> usize {
    app.viewport(&app.row_layout(), budget).start
}

#[test]
fn the_viewport_is_a_windowful_ending_at_a_pinned_view() {
    let app = App::mock();

    assert_eq!(
        shown_from(&app, 4),
        6,
        "pinned to the bottom, the slice is the last screenful"
    );
    assert_eq!(shown_from(&app, 99), 0, "a panel taller than the window");
    assert_eq!(
        shown_from(&app, 0),
        9,
        "a panel with no room still shows the newest row"
    );
}

#[test]
fn the_viewport_centres_on_a_cursor_that_is_not_pinned() {
    let mut app = App::mock();
    go_to_top(&mut app);

    assert_eq!(
        shown_from(&app, 4),
        0,
        "the top of the window is the top of the slice"
    );

    app.conversation.vim.set_cursor(5);
    assert_eq!(
        shown_from(&app, 4),
        3,
        "half a panel either side of the cursor"
    );

    app.conversation.vim.set_cursor(9);
    assert_eq!(
        shown_from(&app, 4),
        6,
        "a slice is never taller than the panel, nor starts past the end"
    );
}

// ---- pages ---------------------------------------------------------

#[test]
fn an_older_page_leaves_the_reader_on_the_message_they_were_reading() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(9));

    assert!(app.apply_older(page(&[-1, 0])));

    assert_eq!(app.conversation.conversation.window.len(), 12);
    assert_eq!(
        reading(&app),
        Some(9),
        "the window moved under the reader, not the reader with it"
    );
    assert!(!app.conversation.conversation.auto_follow());
}

#[test]
fn an_older_page_keeps_a_pinned_view_pinned() {
    let mut app = App::mock();

    assert!(app.apply_older(page(&[-1, 0])));

    assert_eq!(reading(&app), Some(10), "the end did not move");
    assert!(app.conversation.conversation.auto_follow());
}

#[test]
fn a_newer_page_stays_behind_what_the_window_holds() {
    let mut app = App::mock();
    go_to_top(&mut app);

    assert!(app.apply_newer(page(&[11, 12])));

    assert_eq!(app.conversation.conversation.window.newest_id(), Some(12));
    assert_eq!(reading(&app), Some(1), "the reader is still at the top");
}

#[test]
fn a_page_for_another_conversation_is_refused() {
    let mut app = App::mock();
    let before = app.conversation.conversation.window.len();

    assert!(!app.apply_latest(vec![stranger(1)]));
    assert!(!app.apply_older(vec![stranger(1)]));
    assert!(!app.apply_newer(vec![stranger(1)]));

    assert_eq!(
        app.conversation.conversation.window.len(),
        before,
        "a page that arrives late must not empty the window it does not belong to"
    );
    assert_eq!(app.conversation.conversation.window.chat_id, MOCK_CHAT);
}

// ---- events from the feed ------------------------------------------

#[test]
fn an_arrival_lands_at_the_bottom_of_a_pinned_view() {
    let mut app = App::mock();
    assert!(app.conversation.conversation.auto_follow());

    assert!(app.apply_update(&UpdateEvent::NewMessage(message(11, "ping"))));

    assert_eq!(
        reading(&app),
        Some(11),
        "a pinned view follows the conversation"
    );
    assert!(app.conversation.conversation.auto_follow());
}

#[test]
fn an_arrival_does_not_move_a_reader_who_scrolled_away() {
    let mut app = App::mock();
    go_to_top(&mut app);
    let reading_before = reading(&app);
    let len_before = app.conversation.conversation.window.len();

    assert!(app.apply_update(&UpdateEvent::NewMessage(message(11, "ping"))));

    assert_eq!(app.conversation.conversation.window.len(), len_before + 1);
    assert_eq!(
        reading(&app),
        reading_before,
        "the reader stays where they were"
    );
    assert!(!app.conversation.conversation.auto_follow());
}

/// The screen, not only the window, shows the arrival: a pinned view draws the
/// new message at its bottom on the next frame, with no keypress in between.
#[test]
fn an_arrival_is_drawn_on_the_next_frame_of_a_pinned_view() {
    let mut app = App::mock();
    assert!(app.apply_update(&UpdateEvent::NewMessage(message(11, "zq9"))));

    let rows = frame_rows(&app);
    let row = rows
        .iter()
        .position(|row| row.contains("zq9"))
        .expect("the arrival is drawn in the conversation");
    assert!(
        rows[row + 1..].iter().all(|row| !row.contains("See you")),
        "and nothing older is drawn below it"
    );
}

/// The same arrival, on a reader scrolled back to the top: the frame keeps the
/// message they were reading on the row it was on, and the arrival is not drawn.
#[test]
fn an_arrival_leaves_a_scrolled_back_frame_where_the_reader_left_it() {
    let mut app = App::mock();
    go_to_top(&mut app);
    let cursor_before = app.conversation.vim.cursor();
    let anchor = reading(&app).expect("the reader is on a message");
    let anchor_text = text_of(&app, anchor)
        .expect("the message has text")
        .to_owned();
    let row_before = frame_rows(&app)
        .iter()
        .position(|row| row.contains(&anchor_text));

    assert!(app.apply_update(&UpdateEvent::NewMessage(message(11, "zq9"))));

    let rows = frame_rows(&app);
    assert_eq!(
        rows.iter().position(|row| row.contains(&anchor_text)),
        row_before,
        "the message the reader is on keeps its row"
    );
    assert_eq!(
        app.conversation.vim.cursor(),
        cursor_before,
        "the cursor did not move"
    );
}

/// An arrival the conversation already holds leaves it alone: the window
/// deduplicates by identifier, so a message cannot sit in it twice.
///
/// The flat window underneath is a different thing — a record of what the
/// client has been sent, which does not deduplicate — so the event still
/// reports a change. That difference is why the two are fed separately
/// rather than one being derived from the other, and it is why the
/// assertion here is about the conversation rather than about the report.
#[test]
fn an_arrival_the_conversation_already_holds_leaves_it_alone() {
    let mut app = App::mock();
    let before = app.conversation.conversation.window.len();

    let moved = app.apply_update(&UpdateEvent::NewMessage(message(10, "again")));

    assert_eq!(
        app.conversation.conversation.window.len(),
        before,
        "the open window holds one copy of the message"
    );
    assert_eq!(
        text_of(&app, 10),
        Some("See you at the demo."),
        "and the message on show keeps the text it arrived with"
    );
    assert!(moved, "while the flat window recorded what it was sent");
}

/// One event, two windows: the message lands in the conversation on show,
/// and the conversation's unread count moves in the list behind it.
#[test]
fn one_arrival_reaches_both_the_window_and_the_list() {
    let mut app = App::mock();
    let before = unread(&app, MOCK_CHAT);

    assert!(app.apply_update(&UpdateEvent::NewMessage(message(11, "ping"))));

    assert_eq!(reading(&app), Some(11), "the window took the message");
    assert_eq!(
        unread(&app, MOCK_CHAT),
        before + 1,
        "and the list counted it, which is what the panel shows"
    );
}

#[test]
fn an_arrival_keeps_the_highlight_on_its_chat_when_the_list_reorders() {
    let mut app = on_the_chat_list();
    app.handle_key(press(KeyCode::Char('j')));
    let highlighted = app.chats()[app.list.selected_chat].id;
    let moved = app.chats()[2].id;

    assert!(app.apply_update(&UpdateEvent::NewMessage(Message {
        chat_id: moved,
        timestamp: 1_740_000_000,
        ..message(11, "newer")
    })));

    assert_eq!(app.chats()[app.list.selected_chat].id, highlighted);
}

/// The newest message the peer has read, for `chat_id`.
fn read(chat_id: i64, max_id: i64) -> UpdateEvent {
    UpdateEvent::ReadReceipt { chat_id, max_id }
}

/// A read acknowledgement reaching the feed moves the conversation's watermark
/// with nothing else happening: no message arrives, changes or leaves, so the
/// window, the cursor and the reader's place in it are all as they were.
#[test]
fn a_read_acknowledgement_advances_the_open_conversation_and_moves_nothing_else() {
    let mut app = App::mock();
    // Two of the reader's own messages, as the server leaves them: the
    // sample conversation's are every one `Received`, which no sent message
    // ever is.
    app.apply_latest(vec![
        Message {
            id: 20,
            chat_id: MOCK_CHAT,
            text: Cow::Borrowed("mine"),
            timestamp: 1_730_000_600,
            status: MessageStatus::Sent,
            is_outgoing: true,
            reply_to: None,
            media: None,
            is_service: false,
            media_id: None,
        },
        Message {
            id: 21,
            chat_id: MOCK_CHAT,
            text: Cow::Borrowed("also mine"),
            timestamp: 1_730_000_660,
            status: MessageStatus::Sent,
            is_outgoing: true,
            reply_to: None,
            media: None,
            is_service: false,
            media_id: None,
        },
    ]);
    let before = (
        reading(&app),
        app.conversation.vim.cursor(),
        app.conversation.conversation.window.len(),
    );
    let newest = before.0.expect("the window holds messages");

    assert_eq!(
        rows::group_of(&app, 1).receipt,
        rows::Receipt::None,
        "nothing has been read yet, so the group claims nothing"
    );

    assert!(app.apply_update(&read(MOCK_CHAT, newest)));

    assert_eq!(
        app.conversation.conversation.read_watermark(),
        Some(newest),
        "so the group's state is derived from it on the next frame"
    );
    assert_eq!(
        rows::group_of(&app, 1).receipt,
        rows::Receipt::Read,
        "and the state the panel draws follows the feed, without anything else changing"
    );
    assert_eq!(
        (
            reading(&app),
            app.conversation.vim.cursor(),
            app.conversation.conversation.window.len()
        ),
        before,
        "and nothing about the reader's place moved"
    );
}

/// A receipt about a conversation the reader is not in does not touch the one
/// that is — but it is still remembered, so opening that chat shows how far it
/// has been read (AC-15's read half).
#[test]
fn a_read_acknowledgement_for_another_conversation_is_remembered_and_not_applied() {
    let mut app = App::mock();
    let other = MOCK_CHAT + 1;

    assert!(app.apply_update(&read(other, 7)));

    assert_eq!(
        app.conversation.conversation.read_watermark(),
        None,
        "the conversation on show is a different one"
    );

    app.select_chat(1);
    assert_eq!(
        app.conversation.conversation.read_watermark(),
        Some(7),
        "and the chat that owns it is opened carrying what it was told"
    );
}

/// The watermark is a fact about a conversation and not about the page on
/// show, so looking away and coming back finds it as it was.
#[test]
fn a_read_watermark_survives_a_switch_away_and_back() {
    let mut app = App::mock();
    assert!(app.apply_update(&read(MOCK_CHAT, 6)));

    app.select_chat(1);
    app.select_chat(0);

    assert_eq!(
        app.conversation.conversation.read_watermark(),
        Some(6),
        "the view is new and the conversation's reading is not"
    );
}

/// A restart: the mark the last session saved is restored before the first
/// frame, so a conversation opened afterwards carries it, and the next receipt
/// moves the watermark past it. The messages up to it draw as `[read]`.
#[test]
fn a_mark_from_the_last_session_is_on_the_conversation_when_opened() {
    let mut app = App::mock();
    app.drafts.restore_read_marks(vec![(MOCK_CHAT, 6)]);

    app.select_chat(1);
    app.select_chat(0);
    assert_eq!(
        app.conversation.conversation.read_watermark(),
        Some(6),
        "the previous session's reading is back on the page"
    );

    assert!(
        app.apply_update(&read(MOCK_CHAT, 9)),
        "the next receipt is news, and it moves the watermark past the restored one"
    );
    assert_eq!(app.conversation.conversation.read_watermark(), Some(9));
}

/// The wire's watermark can repeat or arrive late, so a lower one is dropped
/// rather than applied, and an acknowledgement that named nothing real is not
/// recorded at all. Both report no change, which is what tells the loop there
/// is nothing to redraw for.
#[test]
fn a_read_acknowledgement_that_says_nothing_new_changes_nothing() {
    let mut app = App::mock();
    assert!(app.apply_update(&read(MOCK_CHAT, 9)));

    for (chat_id, max_id) in [(MOCK_CHAT, 9), (MOCK_CHAT, 4), (MOCK_CHAT, 0)] {
        assert!(
            !app.apply_update(&read(chat_id, max_id)),
            "{chat_id} read up to {max_id} says nothing the reader has not been shown"
        );
    }
    assert_eq!(app.conversation.conversation.read_watermark(), Some(9));
}

/// A receipt while the reader is scrolled back up moves neither the cursor nor
/// the reader's place: a read is not a message arriving, and it is not entitled
/// to move anyone (US-X4).
#[test]
fn a_read_acknowledgement_leaves_a_scrolled_up_reader_where_they_are() {
    let mut app = App::mock();
    app.handle_key(press_ctrl('u'));
    let before = (
        app.conversation.vim.cursor(),
        app.conversation.conversation.auto_follow(),
    );
    assert!(
        !app.conversation.conversation.auto_follow(),
        "the fixture is scrolled back up"
    );

    assert!(app.apply_update(&read(MOCK_CHAT, 10)));

    assert_eq!(
        (
            app.conversation.vim.cursor(),
            app.conversation.conversation.auto_follow()
        ),
        before,
        "and still there after it"
    );
}

// ---- what a window with separators does to search and to motions -----

/// A window spanning three days, with a separator between each and a word
/// worth searching for in more than one of them.
///
/// Every message is the reader's own, a minute apart within its day, so a day
/// is three messages in one group — the shape PR 8 puts on the screen at once:
/// a group, a separator, and (with a watermark) a receipt.
fn across_three_days() -> App {
    let mut app = App::mock();
    app.record_body(53);
    app.conversation
        .conversation
        .window
        .replace((1..=9).map(message_of_day));
    app.conversation.vim.set_total(9);
    app.conversation.vim.set_cursor(8);

    app
}

/// A search finds messages and lands on messages, whatever else is in the
/// window: a separator names no message, carries no identifier, and cannot be
/// walked onto however the walk arrived (AC-20).
#[test]
fn a_search_in_a_window_with_separators_matches_and_lands_on_messages_only() {
    let mut app = across_three_days();
    let layout = app.row_layout();
    let separators: Vec<usize> = layout
        .iter()
        .filter(|span| !span.kind.is_message())
        .map(|span| span.first)
        .collect();
    assert_eq!(separators.len(), 3, "one for each of the three days");

    app.run_search("benchmarks");
    let matched = app.search().ids().to_vec();
    assert_eq!(
        matched,
        vec![102, 104, 106, 108],
        "only message identifiers, which is all a match can be"
    );

    // Every landing the walk can produce, in both directions and across the
    // wrap, is a message row rather than one of the separator rows.
    for key in ['n', 'n', 'n', 'N', 'N'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
        let on = app.conversation.vim.cursor();
        assert!(
            !separators.contains(&rows::first_row_of_message(&layout, on).expect("a message")),
            "{key} landed on a separator row at message {on}"
        );
        assert!(
            layout
                .iter()
                .any(|span| { span.kind.index() == Some(on) && !span.first.eq(&separators[0]) }),
            "{key} left the cursor on a message"
        );
    }
}

/// The landing positions are the messages themselves, which is the whole claim:
/// walking a search crosses separators because it never had to stop on one.
#[test]
fn every_search_landing_is_the_position_of_a_message_it_matched() {
    let mut app = across_three_days();

    app.run_search("benchmarks");
    for _ in 0..5 {
        let on = app.conversation.vim.cursor();
        let id = app
            .conversation
            .conversation
            .window
            .get(on)
            .expect("the cursor names a message the window holds")
            .id;
        assert!(
            app.search().is_match(id),
            "the cursor is on message {id}, which matched"
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    }
}

/// Every motion in the vocabulary lands on a message. The cursor counts
/// messages, so this is structural — but a separator is a row on the screen
/// and only a test proves the two never come apart (AC-21, US-X6).
#[test]
fn no_motion_lands_on_a_separator_row() {
    let mut app = across_three_days();
    let separator_rows: Vec<usize> = app
        .row_layout()
        .iter()
        .filter(|span| !span.kind.is_message())
        .map(|span| span.first)
        .collect();

    let keys = [
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
        press_ctrl('d'),
        press_ctrl('u'),
        press_ctrl('d'),
    ];
    for key in keys {
        app.handle_key(key);
        let on = app.conversation.vim.cursor();
        assert!(
            app.conversation.conversation.window.get(on).is_some(),
            "the cursor at {on} names a message the window holds"
        );
        assert!(
            !separator_rows.contains(
                &rows::first_row_of_message(&app.row_layout(), on)
                    .expect("the message is laid out")
            ),
            "and that message is not a separator row"
        );
    }
}

/// `gg` and `G` are the two ends of the window, and each is a message: the
/// first message of the window is below the first day's separator, and the
/// last is the last message rather than a row after it.
#[test]
fn the_ends_of_the_window_are_messages_and_not_separators() {
    let mut app = across_three_days();
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    assert_eq!(
        app.conversation.vim.cursor(),
        0,
        "gg lands on the first message"
    );

    app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    assert_eq!(
        app.conversation.vim.cursor(),
        8,
        "and G on the newest, neither of which is a separator row"
    );
}

// ---- day-boundary and date jumps (criterion 1) ----------------------

/// `[N]gg` and `[N]G` walk N day boundaries and land on the first message of
/// the day they reach, never on a separator row.
#[test]
fn a_count_prefix_walks_gg_and_g_across_day_boundaries() {
    let mut app = across_three_days();

    // `2gg` from the newest day: two boundaries up, to the oldest day.
    app.handle_key(press(KeyCode::Char('2')));
    go_to_top(&mut app);
    assert_eq!(
        reading(&app),
        Some(101),
        "the first message of the oldest day, not the top of the window"
    );
    assert_eq!(app.pending_jump(), None, "a loaded day costs no fetch");

    // `1G` from there: one boundary back down, to the middle day.
    app.handle_key(press(KeyCode::Char('1')));
    app.handle_key(press(KeyCode::Char('G')));
    assert_eq!(
        reading(&app),
        Some(104),
        "the first message of the day below"
    );
    assert_eq!(app.pending_jump(), None);
}

/// A day the window does not hold is a [`JumpKind::Date`] whose anchor is the
/// day's first unix second in the reader's zone, so the server can be asked for
/// exactly that day.
#[test]
fn a_day_jump_past_the_window_asks_the_server_for_the_day() {
    let mut app = across_three_days();
    app.conversation.vim.set_cursor(0); // the oldest day, 2024-10-27

    app.handle_key(press(KeyCode::Char('1')));
    go_to_top(&mut app);

    let day = crate::date::days_from_civil(crate::date::CivilDate {
        year: 2024,
        month: 10,
        day: 26,
    });
    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: crate::date::day_start(day, 0),
            kind: JumpKind::Date,
        }),
        "a day older than the window is fetched by its first instant"
    );
}

/// A day with no messages is not a boundary, so the walk crosses it without
/// stopping — the reader jumped a boundary, not a calendar day, and no fetch is
/// spent on a lull.
#[test]
fn a_day_walk_crosses_an_empty_day_without_stopping() {
    let mut app = App::mock();
    app.conversation.conversation.window.replace(vec![
        message_on(1, (2024, 10, 27)),
        message_on(2, (2024, 10, 27)),
        message_on(3, (2024, 10, 29)),
        message_on(4, (2024, 10, 29)),
    ]);
    app.conversation.vim.set_total(4);
    app.conversation.vim.set_cursor(3);

    app.handle_key(press(KeyCode::Char('1')));
    go_to_top(&mut app);

    assert_eq!(
        reading(&app),
        Some(1),
        "the 28th has no messages, so the day above is the 27th"
    );
    assert_eq!(app.pending_jump(), None, "and the window answered it");
}

/// `:date <ISO>` goes to the first message of the day, which the window holds
/// here: a cursor move and nothing else.
#[test]
fn a_date_in_the_window_is_a_cursor_move() {
    let mut app = across_three_days();

    run_command_line(&mut app, "date 2024-10-28");

    assert_eq!(reading(&app), Some(104), "the first message of that day");
    assert_eq!(app.pending_jump(), None, "the day was loaded, so no page");
}

/// A date the window does not hold is a date jump, exactly as `[N]gg` is.
#[test]
fn a_date_before_the_window_is_fetched() {
    let mut app = across_three_days();

    run_command_line(&mut app, "date 2024-10-26");

    let day = crate::date::days_from_civil(crate::date::CivilDate {
        year: 2024,
        month: 10,
        day: 26,
    });
    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: crate::date::day_start(day, 0),
            kind: JumpKind::Date,
        })
    );
}

/// A `:date` argument that is not a date is refused by name, and the reader is
/// left where they were.
#[test]
fn a_bad_date_is_refused_by_name() {
    let mut app = across_three_days();

    for (argument, refusal) in [
        ("date", "not a date: "),
        ("date 2024-13-01", "not a date: 2024-13-01"),
        ("date 2024-10-32", "not a date: 2024-10-32"),
        ("date not-a-date", "not a date: not-a-date"),
        ("date 26-10-2024", "not a date: 26-10-2024"),
    ] {
        run_command_line(&mut app, argument);
        assert_eq!(app.status_text(), refusal, "for :{argument}");
        assert_eq!(app.pending_jump(), None, "and nothing was fetched");
        assert_eq!(reading(&app), Some(109), "and the reader stayed put");
    }
}

/// The sentence names the day, in the day-separator vocabulary: a full date
/// for a day past the week, `Today` for the reader's own day.
#[test]
fn a_date_jump_label_names_the_day() {
    let mut app = across_three_days();
    // A clock three weeks on, so 2024-10-26 is past the week and reads as a
    // date rather than a weekday name.
    let now = crate::date::days_from_civil(crate::date::CivilDate {
        year: 2024,
        month: 11,
        day: 16,
    }) * 86_400;
    app.record_now(now, 0);

    run_command_line(&mut app, "date 2024-10-26");
    assert_eq!(app.status_text(), "Jumping to Oct 26, 2024…");

    // Drop the jump in flight, or the next key is swallowed while it waits, and
    // ask for the reader's own day, which the vocabulary calls `Today`.
    app.handle_key(press(KeyCode::Esc));
    run_command_line(&mut app, "date 2024-11-16");
    assert_eq!(app.status_text(), "Jumping to Today…");
}

/// A day or date jump records where the reader was, so `Ctrl-o` after it
/// returns — the rule a jumplist mark is for (Q-04).
#[test]
fn ctrl_o_returns_from_a_date_jump() {
    let mut app = across_three_days();

    run_command_line(&mut app, "date 2024-10-27");
    assert_eq!(reading(&app), Some(101), "the first message of that day");

    app.handle_key(press_ctrl('o'));

    assert_eq!(reading(&app), Some(109), "back where they were");
    assert_eq!(app.pending_jump(), None, "which needed no page");
}

/// A placeholder origin is not recorded, because there is nothing for `Ctrl-o`
/// to land on (G-10): it must not make the key look like it has somewhere to go.
#[test]
fn a_day_jump_from_a_placeholder_records_nothing() {
    let mut app = App::mock();
    app.conversation.conversation.window.replace(vec![
        Message {
            id: -7,
            timestamp: 1_730_000_000,
            ..message(0, "text")
        },
        message_on(2, (2024, 10, 28)),
        message_on(3, (2024, 10, 29)),
    ]);
    app.conversation.vim.set_total(3);
    app.conversation.vim.set_cursor(0);

    app.handle_key(press(KeyCode::Char('1')));
    app.handle_key(press(KeyCode::Char('G')));

    assert_eq!(reading(&app), Some(2), "landed on the next day");
    assert_eq!(
        app.conversation.jumplist.depth(MOCK_CHAT),
        0,
        "a non-positive origin is never a mark"
    );
}

/// Grouping, separators and read state in one window, at the layer that
/// draws them: three groups of three, a separator before each, and the newest
/// group read.
#[test]
fn grouping_separators_and_read_state_agree_in_one_window() {
    let mut app = across_three_days();
    assert!(app.apply_update(&read(MOCK_CHAT, 109)));

    let layout = app.row_layout();
    assert_eq!(
        layout.len(),
        12,
        "nine messages and three separators: {:?}",
        layout.iter().map(|span| span.first).collect::<Vec<_>>()
    );
    // Each separator is the entry immediately before a message, so a day
    // opens with a message one row below its own separator.
    for separator in [0_usize, 4, 8] {
        assert!(
            !layout[separator].kind.is_message(),
            "row {separator} is the separator"
        );
        let under = &layout[separator + 1];
        assert_eq!(
            under.kind.index(),
            Some((separator / 4) * 3),
            "and the message below it opens that day"
        );
    }
    assert!(
        rows::group_of(&app, 0).first,
        "a day boundary is a group break as well as a separator"
    );
    assert_eq!(
        rows::group_of(&app, 8).receipt,
        rows::Receipt::Read,
        "and the newest group is read"
    );
    assert_eq!(
        rows::group_of(&app, 4).receipt,
        rows::Receipt::None,
        "while the first is not: the watermark covers only the last"
    );
}

#[test]
fn service_messages_use_other_rows_after_day_separators() {
    let mut app = App::mock();
    let first = message_on(1, (2024, 11, 1));
    let mut service = message_on(2, (2024, 11, 2));
    service.text = Cow::Borrowed("joined Telegram");
    service.is_service = true;
    app.apply_latest(vec![first, service]);

    let layout = app.row_layout();
    assert_eq!(layout.len(), 4, "two messages and two day separators");
    assert!(matches!(&layout[2].kind, RowKind::Other { .. }));
    assert_eq!(
        layout[3].kind,
        RowKind::Other {
            label: "joined Telegram".into()
        }
    );
    assert_eq!(layout[3].message_id, None);
    assert_eq!(layout[3].len, 1);
    let screen = frame_rows(&app).join("\n");
    assert!(screen.contains("joined Telegram"));
    assert!(!screen.contains("[them] joined Telegram"));
}

#[test]
fn service_hint_starts_new_message_groups() {
    const AT: i64 = 1_730_000_000;
    let mut before = message(1, "before");
    before.timestamp = AT;
    let mut service = message(2, "joined Telegram");
    service.timestamp = AT + 60;
    service.is_service = true;
    let mut after = message(3, "after");
    after.timestamp = AT + 120;

    let mut app = App::mock();
    app.apply_latest(vec![before, service, after]);

    let layout = app.row_layout();
    assert!(layout.iter().any(|span| matches!(
        &span.kind,
        RowKind::Other { label } if label == "joined Telegram"
    )));
    assert!(rows::group_of(&app, 0).last);
    assert!(rows::group_of(&app, 2).first);

    let screen = frame_rows(&app).join("\n");
    assert!(screen.contains("[them] after"));
}

/// Looking away and coming back leaves everything PR 8 derives from the window
/// as it was, and restores the one thing the window does not carry (US-X1).
///
/// The window itself is replaced by the switch, so grouping and the separators
/// are worked out again from the same messages and the read state is put back
/// from what the feed said — which is what makes this a test of the
/// arrangement rather than of a value that never moved.
#[test]
fn grouping_separators_and_read_state_survive_a_switch_away_and_back() {
    let mut app = across_three_days();
    // Through the feed rather than the view's setter: what the feed says is
    // what survives the switch, and a figure nobody was told is not recorded.
    assert!(app.apply_update(&read(MOCK_CHAT, 109)));
    let before = app.row_layout();

    app.select_chat(1);
    app.select_chat(0);
    // The same messages, in the same order, as the conversation being reopened
    // is filled.
    app.conversation
        .conversation
        .window
        .replace((1..=9).map(message_of_day));
    app.conversation.vim.set_total(9);

    assert_eq!(
        app.row_layout(),
        before,
        "the same rows in the same places, worked out again rather than kept"
    );
    assert_eq!(
        app.conversation.conversation.read_watermark(),
        Some(109),
        "and the reading of the conversation, which the switch replaced"
    );
}

/// The messages [`across_three_days`] is built from, so a test can put the
/// same conversation back after a switch without spelling them out twice.
fn message_of_day(id: i64) -> Message {
    let day = (id - 1) / 3;
    Message {
        id: 100 + id,
        chat_id: MOCK_CHAT,
        text: if id % 2 == 0 {
            Cow::Borrowed("benchmarks and more")
        } else {
            Cow::Borrowed("text")
        },
        timestamp: 1_730_000_000 + day * 86_400 + (id - 1) % 3 * 60,
        status: MessageStatus::Sent,
        is_outgoing: true,
        reply_to: None,
        media: None,
        is_service: false,
        media_id: None,
    }
}

/// A message of the sample conversation timestamped on a civil day at UTC.
///
/// The day is spelled `(year, month, day)` so a test can name a `:date`
/// argument as the string a reader would type and still know which window row
/// it is.
fn message_on(id: i64, (year, month, day): (i64, u32, u32)) -> Message {
    let midnight =
        crate::date::days_from_civil(crate::date::CivilDate { year, month, day }) * 86_400;
    Message {
        timestamp: midnight + 3_600,
        ..message(id, "text")
    }
}

/// What PR 8 added to memory is bounded, and this is the part of AC-22 that
/// can be asserted rather than audited.
///
/// **No RSS claim is made.** The project has no measurement harness — no
/// `heaptrack`, no `massif` target, and `docs/memory.md` records the 50 MB
/// ceiling as unmeasured (OQ-09) — so what is checked here is the property
/// that makes the ceiling plausible: nothing PR 8 added grows with history
/// beyond the window that was already bounded.
///
/// Two claims, then: the layout is rebuilt every frame rather than kept, and
/// what it holds is one entry per message plus one per day; and the read state
/// is a single number per conversation however many acknowledgements arrive.
#[test]
fn what_pr_eight_holds_is_bounded_by_the_window_and_the_conversation_count() {
    let mut app = App::mock();
    app.record_body(53);

    // A full window with a day per message: the worst case for separators,
    // and still one row each.
    app.conversation
        .conversation
        .window
        .replace((0..CONVERSATION_WINDOW).map(|day| {
            let day = i64::try_from(day).expect("a window index fits a timestamp");
            Message {
                id: 1_000 + day,
                chat_id: MOCK_CHAT,
                text: Cow::Borrowed("text"),
                timestamp: 1_730_000_000 + day * 86_400,
                status: MessageStatus::Sent,
                is_outgoing: true,
                reply_to: None,
                media: None,
                is_service: false,
                media_id: None,
            }
        }));
    app.conversation.vim.set_total(CONVERSATION_WINDOW);

    let layout = app.row_layout();
    assert_eq!(
        layout.len(),
        CONVERSATION_WINDOW * 2,
        "one entry per message and one separator per day, and nothing else"
    );
    assert_eq!(
        rows::total_rows(&layout),
        CONVERSATION_WINDOW * 2,
        "and one row each: no message grew and no separator did"
    );

    // Read state: one number per conversation, whatever arrives.
    for chat_id in [MOCK_CHAT, MOCK_CHAT + 1] {
        for max_id in [1, 5, 3, 9] {
            let _ = app.apply_update(&read(chat_id, max_id));
        }
    }
    assert_eq!(
        app.drafts.read_receipts.borrow().len(),
        2,
        "four acknowledgements for each of two conversations, and two numbers"
    );
}

/// An unknown arrival signals that the chat list needs reconciliation.
#[test]
fn an_arrival_for_an_unknown_conversation_signals_reconciliation() {
    let mut app = App::mock();

    assert!(app.apply_update(&UpdateEvent::NewMessage(unknown(11))));
    assert_eq!(app.conversation.conversation.window.len(), 10);
}

/// A conversation other than the one on show is still one the list holds,
/// so the arrival reaches the list and stops there.
#[test]
fn an_arrival_for_another_conversation_reaches_the_list_alone() {
    let mut app = App::mock();
    let before = app.conversation.conversation.window.len();

    assert!(
        app.apply_update(&UpdateEvent::NewMessage(stranger(11))),
        "the list holds the conversation the message belongs to"
    );
    assert_eq!(
        app.conversation.conversation.window.len(),
        before,
        "but the window on show is a different conversation"
    );
}

#[test]
fn an_edit_reaches_the_open_conversation() {
    let mut app = App::mock();
    let edit = UpdateEvent::MessageEdited {
        chat_id: MOCK_CHAT,
        message_id: 3,
        new_text: Cow::Borrowed("corrected"),
    };

    assert!(app.apply_update(&edit));
    assert_eq!(text_of(&app, 3), Some("corrected"));
    assert!(
        !app.apply_update(&edit),
        "the same text twice is not a change"
    );
}

#[test]
fn a_deletion_takes_the_message_out_of_the_open_conversation() {
    let mut app = App::mock();

    assert!(app.apply_update(&UpdateEvent::MessagesDeleted {
        message_ids: vec![3],
    }));

    assert_eq!(text_of(&app, 3), None);
    assert_eq!(app.conversation.conversation.window.len(), 9);
    assert_eq!(
        reading(&app),
        Some(10),
        "the reader was on the newest message and still is"
    );
}

/// Three same-side messages a minute apart: one group, three identifiers.
fn a_group_of_three() -> Vec<Message> {
    [0, 60, 120]
        .into_iter()
        .map(|seconds| Message {
            id: 100 + seconds,
            chat_id: MOCK_CHAT,
            text: Cow::Borrowed("text"),
            timestamp: 1_730_000_000 + seconds,
            status: MessageStatus::Sent,
            is_outgoing: true,
            reply_to: None,
            media: None,
            is_service: false,
            media_id: None,
        })
        .collect()
}

/// Where each message of the window stands in its group.
fn places(app: &App) -> Vec<rows::Grouped> {
    (0..app.conversation.conversation.window.len())
        .map(|index| rows::group_of(app, index))
        .collect()
}

/// An edit is a new text for a message that is already there, so it moves no
/// group boundary: membership is decided by who is talking, when, and what
/// the message is about — none of which an edit touches.
#[test]
fn an_edit_inside_a_group_changes_no_group_boundary() {
    let mut app = App::mock();
    app.conversation
        .conversation
        .window
        .replace(a_group_of_three());
    app.record_body(53);

    assert!(app.apply_update(&UpdateEvent::MessageEdited {
        chat_id: MOCK_CHAT,
        message_id: 160,
        new_text: Cow::Borrowed("corrected"),
    }));

    assert_eq!(text_of(&app, 160), Some("corrected"));
    assert_eq!(
        places(&app),
        vec![
            rows::Grouped {
                first: true,
                last: false,
                receipt: rows::Receipt::None
            },
            rows::Grouped {
                first: false,
                last: false,
                receipt: rows::Receipt::None
            },
            rows::Grouped {
                first: false,
                last: true,
                receipt: rows::Receipt::None
            },
        ],
        "the group is the same one it was"
    );
}

/// A deletion takes the message out and leaves the survivors grouped; a
/// group with nothing left in it leaves no row behind either.
#[test]
fn a_deletion_inside_a_group_leaves_the_survivors_grouped() {
    let mut app = App::mock();
    app.conversation
        .conversation
        .window
        .replace(a_group_of_three());
    app.record_body(53);

    assert!(app.apply_update(&UpdateEvent::MessagesDeleted {
        message_ids: vec![160],
    }));

    assert_eq!(
        places(&app),
        vec![
            rows::Grouped {
                first: true,
                last: false,
                receipt: rows::Receipt::None
            },
            rows::Grouped {
                first: false,
                last: true,
                receipt: rows::Receipt::None
            },
        ],
        "the two that are left are still one group"
    );
    let layout = app.row_layout();
    assert_eq!(layout.len(), 3, "two messages and the day's separator");
    assert_eq!(
        rows::total_rows(&layout),
        3,
        "and no row for what was deleted"
    );

    // An emptied group leaves nothing at all: no entry of its own, and no
    // rows for the scrollbar to count.
    assert!(app.apply_update(&UpdateEvent::MessagesDeleted {
        message_ids: vec![100, 220],
    }));
    assert!(app.row_layout().is_empty());
    assert_eq!(rows::total_rows(&app.row_layout()), 0);
}

// ---- fetching ------------------------------------------------------

/// The margin is what stops a fetch from being asked for at every
/// keystroke: near an end, once, and not again while one is in flight.
#[test]
fn a_page_is_asked_for_near_an_end_and_not_before() {
    let mut app = App::mock();
    app.apply_latest(page(&(1..=60).collect::<Vec<_>>()));

    assert!(
        !app.wants_older(),
        "the reader is at the end, not the start"
    );
    assert!(
        !app.wants_newer(),
        "a view pinned to the newest message has nothing to catch up on"
    );

    app.handle_key(press(KeyCode::Char('k')));
    assert!(!app.wants_older());
    assert!(
        app.wants_newer(),
        "the reader has stepped away from the end"
    );

    go_to_top(&mut app);
    assert!(
        app.wants_older(),
        "the reader is at the top of what is loaded"
    );
    assert!(!app.wants_newer());
}

/// The margin is counted in rows, which is what a reader scrolling upwards
/// is counting. Twenty messages that came to fill four rows each is eighty
/// rows of conversation, and a reader on the fourth of them is nowhere near
/// the top of it.
#[test]
fn a_page_is_asked_for_by_rows_rather_than_by_messages() {
    let mut app = App::mock();
    app.record_body(53);
    app.apply_latest(tall_page(10));
    app.conversation.vim.set_cursor(3);

    assert!(
        !app.wants_older(),
        "message 4 begins at row {}, and what is in front of it is a screenful of text rather than one line of window",
        rows::first_row_of_message(&app.row_layout(), 3).expect("the message is laid out")
    );

    app.conversation.vim.set_cursor(0);
    assert!(
        app.wants_older(),
        "and the reader on the first message is near the top of both"
    );
}

#[test]
fn a_fetch_in_flight_is_not_asked_for_twice() {
    let mut app = App::mock();
    assert!(
        app.wants_older(),
        "a window shorter than the margin is near its start"
    );

    app.begin_fetch(FetchDirection::Older);
    assert!(app.is_fetching(FetchDirection::Older));
    assert!(!app.wants_older(), "one page per direction at a time");

    app.end_fetch(FetchDirection::Older);
    assert!(!app.is_fetching(FetchDirection::Older));
    assert!(app.wants_older(), "the direction is open again");
}

/// The directions are tracked apart, so a page in flight in one of them
/// does not hold up the others.
#[test]
fn the_directions_are_tracked_apart() {
    let mut app = App::mock();

    app.begin_fetch(FetchDirection::Latest);
    app.begin_fetch(FetchDirection::Older);

    assert!(app.is_fetching(FetchDirection::Latest));
    assert!(app.is_fetching(FetchDirection::Older));
    assert!(!app.is_fetching(FetchDirection::Newer));

    app.end_fetch(FetchDirection::Latest);
    assert!(!app.is_fetching(FetchDirection::Latest));
    assert!(
        app.is_fetching(FetchDirection::Older),
        "releasing one says nothing about the rest"
    );
}

/// Opening another conversation forgets what was in flight for the old one:
/// the page is coming for a window that is no longer on screen.
#[test]
fn opening_a_conversation_forgets_what_was_in_flight() {
    let mut app = App::mock();
    app.begin_fetch(FetchDirection::Latest);
    app.begin_fetch(FetchDirection::Older);

    app.select_chat(1);

    for direction in [
        FetchDirection::Latest,
        FetchDirection::Older,
        FetchDirection::Newer,
    ] {
        assert!(
            !app.is_fetching(direction),
            "{direction:?} is still in flight"
        );
    }
}

/// A conversation with nothing loaded has no message to count a page from,
/// so the newest page is the only one it can be given.
#[test]
fn an_empty_conversation_is_near_neither_of_its_ends() {
    let mut app = App::mock();
    app.select_chat(1);

    assert!(app.conversation.conversation.window.is_empty());
    assert!(!app.wants_older());
    assert!(!app.wants_newer());
}

#[test]
fn a_direction_the_conversation_has_run_out_of_is_not_asked_for() {
    let mut app = App::mock();
    assert!(app.wants_older());

    app.exhaust(FetchDirection::Older);
    assert!(
        !app.wants_older(),
        "there is nothing in front of the oldest message"
    );

    app.exhaust(FetchDirection::Newer);
    assert!(!app.wants_newer(), "nor behind the newest one");
}

// ---- a conversation opened from the cache --------------------------

/// The conversation the cache tests open: the second in the sample list,
/// which has nothing loaded for it.
const CACHED_CHAT: i64 = 2;

/// Messages of [`CACHED_CHAT`], as the cache would hand them over.
fn cached(ids: &[i64]) -> Vec<Message> {
    ids.iter()
        .map(|id| Message {
            chat_id: CACHED_CHAT,
            ..message(*id, "cached")
        })
        .collect()
}

/// The identifiers the window holds, oldest first.
fn window_ids(app: &App) -> Vec<i64> {
    app.conversation
        .conversation
        .window
        .iter()
        .map(|message| message.id)
        .collect()
}

/// [`CACHED_CHAT`] opened, seeded from the cache, and its newest page asked
/// for — the order the driver does them in.
fn revalidating(ids: &[i64]) -> App {
    let mut app = App::mock();
    app.select_chat(1);
    assert!(
        app.seed_from_cache(CACHED_CHAT, cached(ids)),
        "the seed was expected to land"
    );
    app.begin_fetch(FetchDirection::Latest);
    app
}

/// A warm cache paints the conversation before the network has answered: the
/// rows are there, the reader is at the newest of them, and the forward page
/// that will confirm them is still on its way.
#[test]
fn a_warm_cache_fills_a_conversation_before_its_page_lands() {
    let mut app = App::mock();
    app.select_chat(1);
    assert!(app.apply_update(&read(CACHED_CHAT, 6)));

    assert!(app.seed_from_cache(CACHED_CHAT, cached(&[5, 6, 7])));

    assert_eq!(window_ids(&app), [5, 6, 7]);
    assert_eq!(app.conversation.vim.total(), 3);
    assert_eq!(app.conversation.vim.cursor(), 2, "at the newest message");
    assert!(app.conversation.conversation.auto_follow());
    assert_eq!(
        app.conversation.conversation.read_watermark(),
        Some(6),
        "the watermark is the feed's, and the cache does not move it"
    );
    assert!(
        !app.is_revalidating(),
        "nothing is on its way until the page is asked for"
    );

    app.begin_fetch(FetchDirection::Newer);

    assert!(app.is_revalidating());
    assert_eq!(app.status_text(), REVALIDATING_LABEL);
}

/// The forward page appends to what the cache showed and, reaching the end,
/// confirms it: the wait is over without any row being replaced.
#[test]
fn the_forward_page_confirms_what_the_cache_showed() {
    let mut app = revalidating(&[5, 6, 7]);
    app.conversation.vim.set_cursor(0);

    app.end_fetch(FetchDirection::Latest);
    app.begin_fetch(FetchDirection::Newer);
    assert!(app.is_revalidating());

    assert!(app.apply_newer(cached(&[8, 9])));
    app.tail_confirmed();
    app.end_fetch(FetchDirection::Newer);

    assert_eq!(window_ids(&app), [5, 6, 7, 8, 9], "the page appended");
    assert_eq!(app.conversation.vim.total(), 5);
    assert!(!app.conversation.cached);
    assert!(!app.is_revalidating());
    assert_ne!(app.status_text(), REVALIDATING_LABEL);
}

/// A seed is only for a conversation that has just been opened and has
/// nothing better on show: any other is refused and leaves the window as it
/// was.
#[test]
fn a_seed_is_refused_where_it_would_cover_something() {
    // Nothing open.
    let mut app = App::new();
    assert!(!app.seed_from_cache(CACHED_CHAT, cached(&[1])));

    // Another conversation than the one on show.
    let mut app = App::mock();
    app.select_chat(1);
    assert!(!app.seed_from_cache(3, cached(&[1])));
    assert!(app.conversation.conversation.window.is_empty());

    // The right identifier, but messages from somewhere else.
    assert!(!app.seed_from_cache(CACHED_CHAT, page(&[1, 2])));
    assert!(app.conversation.conversation.window.is_empty());
    assert!(!app.conversation.cached);

    // A window that already holds the conversation.
    let mut app = App::mock();
    assert!(!app.seed_from_cache(MOCK_CHAT, page(&[1, 2])));
    assert_eq!(window_ids(&app), (1..=10).collect::<Vec<_>>());

    // The newest page has already landed.
    let mut app = App::mock();
    app.select_chat(1);
    assert!(app.apply_latest(cached(&[8, 9])));
    assert!(!app.seed_from_cache(CACHED_CHAT, cached(&[1, 2, 3])));
    assert_eq!(window_ids(&app), [8, 9]);
    assert!(!app.conversation.cached);
}

/// An empty cache is no seed at all, and the conversation opens exactly as
/// it did before there was one: empty, and waiting on the `Loading…` row.
#[test]
fn a_cold_cache_opens_a_conversation_as_before() {
    let mut app = App::mock();
    app.select_chat(1);

    assert!(!app.seed_from_cache(CACHED_CHAT, Vec::new()));
    app.begin_fetch(FetchDirection::Latest);

    assert!(app.conversation.conversation.window.is_empty());
    assert!(!app.conversation.cached);
    assert!(!app.is_revalidating(), "the `Loading…` row says this one");
    assert_ne!(app.status_text(), REVALIDATING_LABEL);
}

/// An arrival over a cached window waits for the page that confirms the run:
/// shown straight on, it would stand past a hole. The page lands first and
/// the held arrival joins it, and once the run is confirmed an arrival lands
/// on the window the way it lands on any other.
#[test]
fn an_arrival_over_a_cached_window_waits_for_its_page() {
    let mut app = revalidating(&[5, 6, 7]);
    app.end_fetch(FetchDirection::Latest);
    app.begin_fetch(FetchDirection::Newer);

    // Recorded in the list — that is what `true` says — but not shown: the
    // stored rows end at 7, and past them is a hole until the page fills it.
    assert!(app.apply_update(&UpdateEvent::NewMessage(Message {
        chat_id: CACHED_CHAT,
        ..message(8, "live")
    })));
    assert_eq!(window_ids(&app), [5, 6, 7]);
    assert!(
        app.is_revalidating(),
        "an arrival is not the confirming page"
    );

    // The confirming page lands: the held arrival joins the run, and a
    // following view is at its end.
    app.end_fetch(FetchDirection::Newer);
    assert!(app.apply_newer(cached(&[8])));
    assert_eq!(window_ids(&app), [5, 6, 7, 8]);
    assert_eq!(
        app.conversation.vim.cursor(),
        3,
        "a following view follows the run's end"
    );

    app.tail_confirmed();
    assert!(app.apply_update(&UpdateEvent::NewMessage(Message {
        chat_id: CACHED_CHAT,
        ..message(9, "live")
    })));
    assert_eq!(
        window_ids(&app),
        [5, 6, 7, 8, 9],
        "a confirmed window takes arrivals directly"
    );
    assert_eq!(app.conversation.vim.cursor(), 4, "and the view follows one");

    assert!(app.apply_latest(cached(&[6, 7, 8, 9])));
    assert_eq!(window_ids(&app), [6, 7, 8, 9]);
}

/// A cached window is not paged from while its confirming page is on its way:
/// the cursor that would anchor a page describes nothing yet. Once the page
/// lands, paging is what it always was.
#[test]
fn a_cached_window_is_not_paged_from_until_its_page_lands() {
    let mut app = revalidating(&[5]);
    app.end_fetch(FetchDirection::Latest);
    app.begin_fetch(FetchDirection::Newer);

    app.conversation.conversation.unfollow();
    assert!(!app.wants_newer(), "the confirming page owns the direction");

    app.end_fetch(FetchDirection::Newer);
    app.tail_confirmed();

    assert!(
        app.wants_older(),
        "a one-message window is near its start, and asks"
    );
}

/// A revalidation that fails says so like any other page, and the cached
/// rows stay readable underneath: the cache never talks over a failure.
#[test]
fn a_failed_revalidation_still_says_so() {
    let mut app = revalidating(&[5, 6, 7]);

    // Written while the page is still on its way, the failure outranks the
    // wait.
    app.ui.status = "history: flood wait".to_owned();
    assert_eq!(app.status_text(), "history: flood wait");

    app.end_fetch(FetchDirection::Latest);

    assert_eq!(app.status_text(), "history: flood wait");
    assert!(!app.is_revalidating(), "nothing is on its way now");
    assert_eq!(window_ids(&app), [5, 6, 7], "and the rows are still there");
}

/// Leaving a cached conversation leaves its flag behind: the next one opens
/// as though nothing had been seeded.
#[test]
fn leaving_a_cached_conversation_forgets_where_it_came_from() {
    let mut app = revalidating(&[5, 6, 7]);

    app.select_chat(2);
    assert!(!app.conversation.cached);

    app.select_chat(1);
    app.begin_fetch(FetchDirection::Latest);
    assert!(!app.is_revalidating());
}

// ---- `gg` and the unread messages ----------------------------------

/// `gg` is Vim's top-of-buffer when there is nothing unread to be taken to,
/// which is the conversation the reader is already in.
#[test]
fn gg_with_nothing_unread_is_the_top_of_the_window() {
    let mut app = App::mock();

    go_to_top(&mut app);

    assert_eq!(app.conversation.vim.cursor(), 0);
    assert_eq!(app.pending_jump(), None, "there is nowhere to be taken to");
    assert!(!app.conversation.conversation.auto_follow());
}

#[test]
fn gg_with_no_conversation_open_moves_nothing() {
    let mut app = App::new();

    go_to_top(&mut app);

    assert_eq!(app.conversation.vim.cursor(), 0);
    assert_eq!(app.pending_jump(), None);
}

/// The unread messages are the newest ones there are, so a window that ends
/// where the conversation does holds them: `gg` lands on the first of them
/// without a round trip.
#[test]
fn gg_with_unread_loaded_lands_on_the_first_of_them() {
    let mut app = with_unread(2, 10);

    go_to_top(&mut app);

    assert_eq!(
        reading(&app),
        Some(9),
        "the newest message is 10, and two of them are unread"
    );
    assert_eq!(app.pending_jump(), None, "so no page was needed");
    assert!(
        !app.conversation.conversation.auto_follow(),
        "the reader moved off the end"
    );
}

/// Identifiers have gaps wherever messages were deleted, so counting back
/// from the newest by number can name a message that does not exist. A window
/// that ends where the conversation does is the exception: the unread
/// messages are the newest ones there are, so they are counted back by
/// position and land exactly.
#[test]
fn a_window_that_ends_the_conversation_lands_where_the_numbers_do_not() {
    let mut app = with_unread(3, 20);
    app.apply_latest(page(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 20]));

    go_to_top(&mut app);

    assert_eq!(
        reading(&app),
        Some(8),
        "the third from the end — counting back three from 20 would name 18, \
         which is not a message this conversation has"
    );
    assert_eq!(app.pending_jump(), None);
}

/// Counting from the end is only an answer when the window reaches the end,
/// and only when the unread messages fit inside it.
#[test]
fn counting_from_the_end_needs_a_window_that_holds_the_unread_ones() {
    assert_eq!(coordinate::landing_position(10, 0), None, "nothing unread");
    assert_eq!(coordinate::landing_position(10, 3), Some(7));
    assert_eq!(
        coordinate::landing_position(3, 3),
        Some(0),
        "the whole window"
    );
    assert_eq!(
        coordinate::landing_position(3, 4),
        None,
        "they reach past the window, so counting them from the end would land \
         on a message that is not one of them"
    );
    assert_eq!(
        coordinate::landing_position(0, 1),
        None,
        "and an empty window"
    );
}

/// A target the window does not hold is handed to the caller, and asking
/// again while it is on its way produces the same intent rather than another
/// one: holding the key must not stack requests.
#[test]
fn a_jump_the_window_cannot_answer_is_asked_for_once() {
    let mut app = with_unread_out_of_reach(2);

    go_to_top(&mut app);

    let expected = Jump {
        peer_id: MOCK_CHAT,
        target_id: 19,
        kind: JumpKind::Unread,
    };
    assert_eq!(
        app.pending_jump(),
        Some(expected),
        "counting back two from 20"
    );

    go_to_top(&mut app);
    assert_eq!(app.pending_jump(), Some(expected), "the same place, once");
}

/// The completion puts the reader on the message they jumped to, and the
/// window it landed in is surrounded by the unknown on both sides.
#[test]
fn a_jump_lands_the_reader_on_the_message_it_was_for() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);
    assert!(app.pending_jump().is_some());

    assert!(app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19));

    assert_eq!(reading(&app), Some(19));
    assert_eq!(app.pending_jump(), None, "the jump is over");
    assert!(!app.conversation.conversation.auto_follow());
    assert!(
        !app.conversation.conversation.window.exhausted_older
            && !app.conversation.conversation.window.exhausted_newer,
        "a window that jumped has no edge the one before it can vouch for"
    );
}

/// A page that does not hold the target: the reader is put on the first
/// message after it, which is the nearest the page came.
#[test]
fn a_jump_that_missed_its_target_lands_on_the_nearest_message_after_it() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);

    assert!(app.apply_jump(&page(&[16, 17, 20, 21]), 19));

    assert_eq!(reading(&app), Some(20));
}

/// And an estimate past everything the page holds lands on the newest of it:
/// an estimate that outran the conversation, which the nearest survivor
/// answers honestly.
#[test]
fn a_jump_past_the_page_lands_on_its_newest_message() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);

    assert!(app.apply_jump(&page(&[1, 2, 3]), 19));

    assert_eq!(reading(&app), Some(3));
}

/// However it ended, the jump is over: an empty page leaves the reader where
/// they were rather than wedging the key.
#[test]
fn a_jump_that_came_back_empty_leaves_the_reader_where_they_were() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);
    let before = app.conversation.conversation.window.len();

    assert!(!app.apply_jump(&[], 19));

    assert_eq!(app.pending_jump(), None, "the key is free again");
    assert_eq!(
        app.conversation.conversation.window.len(),
        before,
        "and the window is untouched"
    );
}

/// A page for a jump the reader has abandoned: opening another conversation
/// is the reader saying they are no longer going there.
#[test]
fn a_jump_for_a_conversation_that_is_no_longer_open_is_dropped() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);
    assert!(app.pending_jump().is_some());

    app.select_chat(1);

    assert!(!app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19));
    assert_eq!(app.pending_jump(), None);
    assert!(
        app.conversation.conversation.window.is_empty(),
        "the conversation that was opened kept its empty window"
    );
}

/// A page naming another conversation is refused even when the target
/// matches: a window belongs to one conversation.
#[test]
fn a_jump_page_for_another_conversation_is_refused() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);
    let before = app.conversation.conversation.window.len();

    assert!(!app.apply_jump(&[stranger(19)], 19));

    assert_eq!(app.conversation.conversation.window.len(), before);
    assert_eq!(app.pending_jump(), None, "and the jump is over");
}

/// A page for a target nobody is waiting for: the reader asked for one
/// place, and the fetch that comes back is for another.
#[test]
fn a_jump_page_for_another_target_is_refused() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);
    let before = app.conversation.conversation.window.len();

    assert!(!app.apply_jump(&page(&[16, 17, 18, 19, 20]), 18));

    assert_eq!(app.conversation.conversation.window.len(), before);
    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: 19,
            kind: JumpKind::Unread,
        }),
        "the jump the reader did ask for is still the one being waited on"
    );
}

/// While a jump is on its way only `Esc` answers: a key that moved the cursor
/// would move it out from under the page that is coming, so `G` no longer
/// gets to say "take me to the end instead". `Esc` drops the jump and leaves
/// the reader where they were, and the page is dropped when it lands.
#[test]
fn escape_is_the_only_answer_while_a_jump_is_in_flight() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);
    assert!(app.pending_jump().is_some());
    let before = app.conversation.vim.cursor();

    app.handle_key(press(KeyCode::Char('G')));

    assert_eq!(
        app.pending_jump().map(|jump| jump.target_id),
        Some(19),
        "another key is swallowed rather than answered"
    );
    assert_eq!(app.conversation.vim.cursor(), before, "and moves nothing");

    app.handle_key(press(KeyCode::Esc));
    assert_eq!(app.pending_jump(), None, "`Esc` drops the jump");
    assert_eq!(
        app.conversation.vim.cursor(),
        before,
        "and leaves the reader put"
    );
    assert!(
        !app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19),
        "the page that was on its way has nobody waiting for it"
    );
}

/// `G` after the jump is over still means what it always meant.
#[test]
fn the_end_of_the_conversation_still_follows_the_reader() {
    let mut app = with_unread_out_of_reach(2);
    go_to_top(&mut app);
    go_to_top(&mut app);
    assert!(app.pending_jump().is_some());

    app.handle_key(press(KeyCode::Esc));

    app.handle_key(press(KeyCode::Char('G')));
    assert!(app.conversation.conversation.auto_follow());
}

/// The contrapositive of what used to hold: a window that was replaced no
/// longer invalidates the match list, because a match is a message
/// identifier rather than a position in the window that was on screen.
#[test]
fn a_jump_keeps_the_match_list() {
    let mut app = with_unread_out_of_reach(2);
    run_search_line(&mut app, "text");
    assert!(
        app.search().is_match(3),
        "the loaded window matched message 3"
    );

    go_to_top(&mut app);
    assert!(app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19));

    assert!(app.search().is_active(), "the search survives the jump");
    assert!(
        app.search().is_match(3),
        "and still remembers the places it found"
    );
}

/// The other half: loading the newest page replaces the window, and the
/// match list is places, which survive that too.
#[test]
fn a_latest_page_keeps_the_match_list() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");
    assert!(app.search().is_match(7), "the sample match is message 7");

    assert!(app.apply_latest(page(&[5, 6, 7, 8, 9, 10])));

    assert!(app.search().is_active());
    assert!(app.search().is_match(7));
}

/// The test that fails the moment someone puts a `clear` back into
/// `apply_jump`: `n` walks across the boundary instead of restarting.
#[test]
fn n_crosses_a_jump_boundary() {
    let mut app = with_unread_out_of_reach(2);
    run_search_line(&mut app, "text");
    assert!(app.apply_searched(MOCK_CHAT, "text", vec![3, 7, 19, 25], 4));
    assert_eq!(
        reading(&app),
        Some(3),
        "the walk starts at the oldest match"
    );

    app.handle_key(press(KeyCode::Char('n')));
    assert_eq!(reading(&app), Some(7), "a loaded match is a cursor move");

    app.handle_key(press(KeyCode::Char('n')));
    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: 19,
            kind: JumpKind::Match,
        }),
        "an unloaded match is a jump of its own kind, on the same fetch path `gg` takes"
    );

    assert!(app.apply_jump(&page(&[19, 20, 21, 22, 23, 24, 25]), 19));
    assert_eq!(reading(&app), Some(19));

    app.handle_key(press(KeyCode::Char('n')));
    assert_eq!(
        reading(&app),
        Some(25),
        "the walk continues from the jumped-to match, not from the top"
    );
}

#[test]
fn a_jump_in_flight_is_what_the_status_line_says() {
    let mut app = with_unread_out_of_reach(2);
    app.ui.status = "3 conversation(s)".to_string();

    assert_eq!(app.status_text(), "3 conversation(s)");

    go_to_top(&mut app);
    assert_eq!(app.status_text(), JUMP_LABEL);

    app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19);
    assert_eq!(
        app.status_text(),
        "3 conversation(s)",
        "the line goes back to what it was saying once the jump is over"
    );
}

// ---- `n`/`N`, a match the window does not hold ----------------------

/// An `n`/`N` match the loaded window does not hold carries its own sentence in
/// flight rather than borrowing the first unread one: the row the panel draws
/// says `Jumping to the match…`, which is what the key was asked to do.
///
/// A search is up during the walk and a search outranks a jump on the status
/// line (`DESIGN.md`, the ranking), so the in-flight sentence is read through
/// [`App::jump_label`] — the one the panel draws — rather than `status_text`.
#[test]
fn an_unloaded_match_jump_says_it_is_a_match_jump() {
    let mut app = with_unread_out_of_reach(2);
    run_search_line(&mut app, "text");
    assert!(app.apply_searched(MOCK_CHAT, "text", vec![3, 7, 19, 25], 4));

    // Forward: 3 -> 7 are loaded; 19 is not, so `n` asks for it.
    app.handle_key(press(KeyCode::Char('n')));
    app.handle_key(press(KeyCode::Char('n')));

    assert_eq!(
        app.pending_jump().map(|jump| jump.kind),
        Some(JumpKind::Match),
        "an unloaded match is its own kind, not the first unread's"
    );
    assert_eq!(
        app.jump_label(),
        JUMP_MATCH_LABEL,
        "and the panel says where it is going"
    );

    // Backward is the same kind: `N` from the oldest match wraps to the newest,
    // 25, which is also outside the window.
    let mut app = with_unread_out_of_reach(2);
    run_search_line(&mut app, "text");
    assert!(app.apply_searched(MOCK_CHAT, "text", vec![3, 7, 19, 25], 4));
    app.handle_key(press(KeyCode::Char('N')));

    assert_eq!(
        app.pending_jump().map(|jump| jump.kind),
        Some(JumpKind::Match),
        "`N` takes the same kind the other way"
    );
    assert_eq!(app.jump_label(), JUMP_MATCH_LABEL);
}

/// A match the window holds is a cursor move: no fetch, and nothing in flight,
/// so the walk stays the search's own and no jump sentence is said.
#[test]
fn a_loaded_match_moves_without_a_fetch_or_a_jump_label() {
    let mut app = App::mock();
    // `the` starts a word in six of the sample messages, all of them loaded.
    run_search_line(&mut app, "the");
    let first = reading(&app);

    app.handle_key(press(KeyCode::Char('n')));

    assert_ne!(reading(&app), first, "the walk moved the cursor");
    assert_eq!(app.pending_jump(), None, "a loaded match costs no fetch");
    assert!(
        !app.status_text().contains("Jumping"),
        "and no jump sentence is said: {:?}",
        app.status_text()
    );
}

/// The unavailable case follows the reply/search rule, not `gg`'s silence: a
/// match jump whose fetch came back empty writes the refusal. The active search
/// outranks it on the line (rank 5 over the flash's 8), so the flash is what is
/// pinned — the reader keeps reading the search until it clears.
#[test]
fn a_match_jump_that_came_back_empty_writes_the_refusal() {
    let mut app = with_unread_out_of_reach(2);
    run_search_line(&mut app, "text");
    assert!(app.apply_searched(MOCK_CHAT, "text", vec![3, 7, 19, 25], 4));
    app.handle_key(press(KeyCode::Char('n')));
    app.handle_key(press(KeyCode::Char('n')));
    assert_eq!(
        app.pending_jump().map(|jump| jump.kind),
        Some(JumpKind::Match)
    );

    let before = app.conversation.conversation.window.len();
    assert!(!app.apply_jump(&[], 19));

    assert_eq!(
        app.ui.status, JUMP_UNAVAILABLE,
        "the match jump flashes rather than keeping `gg`'s silence"
    );
    assert_eq!(app.pending_jump(), None, "and the key is free again");
    assert_eq!(app.conversation.conversation.window.len(), before);
}

// ---- `gd`, the message a reply quotes ------------------------------

/// A message of the sample conversation that quotes `reply_to`.
fn reply(id: i64, reply_to: i64) -> Message {
    Message {
        reply_to: Some(reply_to),
        ..message(id, "text")
    }
}

/// A window whose middle message quotes 19, which is nowhere near it.
fn with_a_reply_to_19() -> App {
    let mut app = App::mock();
    app.apply_latest(vec![message(1, "text"), reply(2, 19), message(3, "text")]);
    app.handle_key(press(KeyCode::Char('k')));
    app
}

/// `gd`, as a reader types it.
fn go_to_reply(app: &mut App) {
    app.handle_key(press(KeyCode::Char('g')));
    app.handle_key(press(KeyCode::Char('d')));
}

/// A window whose middle message quotes the one before it, which is on
/// screen: `gd` here is a cursor move and nothing else, and `Ctrl-o` is the
/// way back.
fn with_a_loaded_quote() -> App {
    let mut app = App::mock();
    app.apply_latest(vec![message(1, "text"), reply(2, 1), message(3, "text")]);
    app.handle_key(press(KeyCode::Char('k')));
    app
}

/// A quote the window already holds is a cursor move and nothing else: a
/// round trip for a message on screen would put the reader through the same
/// window twice to arrive where they already were.
#[test]
fn gd_on_a_loaded_quote_is_a_cursor_move() {
    let mut app = App::mock();
    app.apply_latest(vec![message(1, "text"), reply(2, 1), message(3, "text")]);
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(2), "the reply is under the cursor");

    go_to_reply(&mut app);

    assert_eq!(
        reading(&app),
        Some(1),
        "and the reader is on what it quotes"
    );
    assert_eq!(
        app.pending_jump(),
        None,
        "so nothing was asked of the network"
    );
}

/// A quote the window does not hold is the same jump `gg` makes, and says so.
#[test]
fn gd_on_a_quote_out_of_the_window_asks_for_it() {
    let mut app = with_a_reply_to_19();

    go_to_reply(&mut app);

    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: 19,
            kind: JumpKind::Reply,
        })
    );
}

/// A message that quotes nothing has nowhere to go, and the refusal says
/// which key would have gone somewhere.
#[test]
fn gd_on_a_message_that_quotes_nothing_refuses() {
    let mut app = App::mock();
    app.apply_latest(page(&[1, 2, 3]));
    app.handle_key(press(KeyCode::Char('k')));

    go_to_reply(&mut app);

    assert_eq!(app.status_text(), NOT_A_REPLY);
    assert_eq!(app.pending_jump(), None);
    assert_eq!(reading(&app), Some(2), "and the reader stays put");
}

/// A quote the client does not hold at all: the fetch came back with
/// nothing, so there is no page to land in and the reader is told why the
/// jump ended rather than left waiting for a key that will never work again.
#[test]
fn a_reply_jump_that_came_back_empty_says_the_message_is_gone() {
    let mut app = with_a_reply_to_19();
    go_to_reply(&mut app);
    let before = app.conversation.conversation.window.len();

    assert!(!app.apply_jump(&[], 19));

    assert_eq!(app.status_text(), JUMP_UNAVAILABLE);
    assert_eq!(app.pending_jump(), None, "and the key is free again");
    assert_eq!(app.conversation.conversation.window.len(), before);
}

/// The label names where the reader is going, so it differs by jump: a jump
/// to a reply is not a jump to the first unread message, and saying so is
/// the difference between a fetch that was asked for and one that was not.
#[test]
fn the_label_says_which_jump_is_in_flight() {
    let mut app = with_unread_out_of_reach(2);

    go_to_top(&mut app);
    assert_eq!(app.status_text(), JUMP_LABEL, "`gg` is the first unread");

    app.handle_key(press(KeyCode::Esc));

    let mut app = with_a_reply_to_19();
    go_to_reply(&mut app);
    assert_eq!(app.status_text(), JUMP_REPLY_LABEL);
    assert_eq!(
        app.jump_label(),
        JUMP_REPLY_LABEL,
        "the panel says the same"
    );
}

// ---- `Ctrl-o` and `Ctrl-i`, back and forward -------------------------

/// A reply jump the window can answer, remembered: `gd` on a quote that is
/// on screen still moves the reader away from where they were standing, and
/// `Ctrl-o` is how they get back.
#[test]
fn a_reply_jump_records_where_the_reader_was() {
    let mut app = with_a_loaded_quote();

    go_to_reply(&mut app);
    assert_eq!(reading(&app), Some(1), "the reader is on the quote");

    app.handle_key(press_ctrl('o'));

    assert_eq!(reading(&app), Some(2), "and back where they were standing");
    assert_eq!(app.pending_jump(), None, "which needed no page");
}

/// And forward again, which is the other half of the same walk.
#[test]
fn ctrl_i_takes_the_reader_forward_again() {
    let mut app = with_a_loaded_quote();
    go_to_reply(&mut app);
    app.handle_key(press_ctrl('o'));

    app.handle_key(press_ctrl('i'));

    assert_eq!(reading(&app), Some(1), "back to the quoted message");
    assert_eq!(app.pending_jump(), None);
}

/// `Ctrl-n` is the same forward step as `Ctrl-i`, for terminals that send
/// `Ctrl-i` as `Tab`: it walks the jumplist forward the same way.
#[test]
fn ctrl_n_takes_the_reader_forward_again() {
    let mut app = with_a_loaded_quote();
    go_to_reply(&mut app);
    app.handle_key(press_ctrl('o'));

    app.handle_key(press_ctrl('n'));

    assert_eq!(reading(&app), Some(1), "back to the quoted message");
    assert_eq!(app.pending_jump(), None);
}

/// And `Ctrl-n` fetches the same way when the mark is off screen: a return
/// across a replaced window is a jump of its own, and the second key asks for
/// it exactly as `Ctrl-i` would.
#[test]
fn ctrl_n_is_the_forward_step_across_a_replaced_window() {
    let mut app = with_a_reply_to_19();
    go_to_reply(&mut app);
    assert!(app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19));
    app.handle_key(press_ctrl('o'));
    assert!(app.apply_jump(&page(&[1, 2, 3, 4, 5]), 2));

    app.handle_key(press_ctrl('n'));

    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: 19,
            kind: JumpKind::Forward,
        }),
        "message 19 is not in the window the return replaced"
    );
    assert_eq!(app.status_text(), JUMP_FORWARD_LABEL);
}

/// One fetch at a time, on either forward key: a `Ctrl-n` asked for while a
/// page is already on its way is swallowed rather than replacing the jump the
/// reader is still waiting for.
#[test]
fn a_forward_asked_for_while_a_jump_is_on_its_way_is_ignored() {
    let mut app = with_a_reply_to_19();
    go_to_reply(&mut app);
    let waiting = app.pending_jump();

    app.handle_key(press_ctrl('n'));

    assert_eq!(app.pending_jump(), waiting, "the key is swallowed");
}

/// The jump that took the reader away replaced the window, so the mark they
/// left behind is not on screen any more: a return is then a jump of its own,
/// on the same terms as the one they asked for, and it says so.
#[test]
fn a_return_across_a_replaced_window_is_a_jump_of_its_own() {
    let mut app = with_a_reply_to_19();
    go_to_reply(&mut app);
    assert!(app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19));

    app.handle_key(press_ctrl('o'));

    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: 2,
            kind: JumpKind::Back,
        }),
        "message 2 is not in the window the jump replaced"
    );
    assert_eq!(app.status_text(), JUMP_BACK_LABEL);

    assert!(app.apply_jump(&page(&[1, 2, 3, 4, 5]), 2));
    assert_eq!(reading(&app), Some(2), "the reader is back where they were");

    app.handle_key(press_ctrl('i'));
    assert_eq!(
        app.pending_jump(),
        Some(Jump {
            peer_id: MOCK_CHAT,
            target_id: 19,
            kind: JumpKind::Forward,
        })
    );
    assert_eq!(app.status_text(), JUMP_FORWARD_LABEL);
}

/// One fetch at a time: a return asked for while a page is on its way is
/// swallowed rather than replacing the jump the reader is still waiting for.
#[test]
fn a_return_asked_for_while_a_jump_is_on_its_way_is_ignored() {
    let mut app = with_a_reply_to_19();
    go_to_reply(&mut app);
    let waiting = app.pending_jump();

    app.handle_key(press_ctrl('o'));
    assert_eq!(app.pending_jump(), waiting, "the key is swallowed");

    app.jump_back();
    assert_eq!(
        app.pending_jump(),
        waiting,
        "and calling it directly does not walk the list either"
    );
}

/// A placeholder remains available after a page replaces the window.
#[test]
fn a_page_around_keeps_the_placeholder_and_ctrl_o_returns_to_it() {
    let mut app = App::mock();
    app.apply_latest(vec![reply(-7, 19), message(1, "text"), message(3, "text")]);
    app.handle_key(press(KeyCode::Char('k')));
    app.handle_key(press(KeyCode::Char('k')));
    go_to_reply(&mut app);
    assert!(app.apply_jump(&page(&[16, 17, 18, 19, 20]), 19));
    app.handle_key(press_ctrl('o'));
    assert_eq!(app.pending_jump(), None);
    assert_eq!(reading(&app), Some(-7));
}

#[test]
fn confirming_a_send_renames_the_placeholder_mark() {
    let mut app = App::mock();
    app.apply_latest(vec![message(-7, "pending")]);
    app.conversation.jumplist.record(MOCK_CHAT, -7);
    assert!(app.confirm_sent(-7, message(42, "sent")));
    assert_eq!(app.conversation.jumplist.back(MOCK_CHAT, 42), Some(42));
}

#[test]
fn a_placeholder_with_no_row_is_refused_without_a_request() {
    let mut app = App::mock();
    app.apply_latest(page(&[1, 3]));
    app.go_to_search_hit(-7);
    assert_eq!(app.pending_jump(), None);
    assert_eq!(app.status_text(), JUMP_UNAVAILABLE);
    assert_eq!(reading(&app), Some(3));
}

/// Q5: `Ctrl-i` is the same byte as `Tab` on a terminal that does not report
/// modifiers. Bare `Tab` stays the pane switch — and stays *only* that, so
/// forward navigation is unreachable there and `Ctrl-o` carries the criterion
/// alone.
#[test]
fn a_bare_tab_cycles_panes_and_is_not_forward_navigation() {
    let mut app = with_a_loaded_quote();
    go_to_reply(&mut app);
    app.handle_key(press_ctrl('o'));
    assert_eq!(app.ui.focus, Focus::Conversation);

    app.handle_key(press(KeyCode::Tab));

    assert_eq!(
        app.ui.focus,
        Focus::Input,
        "`Tab` is the pane switch, whatever byte a terminal sent"
    );
    assert_eq!(reading(&app), Some(2), "and it walked nothing");

    app.handle_key(press(KeyCode::BackTab));
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(reading(&app), Some(2), "nor did the other way");

    app.handle_key(press_ctrl('i'));
    assert_eq!(reading(&app), Some(1), "a reported `Ctrl-i` still walks");
}

// ---- the jumplist survives a conversation switch --------------------

/// The back/forward marks are keyed by conversation, so leaving one and
/// returning finds them where they were: `Ctrl-o` walks into the mark taken
/// before the switch rather than into nothing.
#[test]
fn marks_survive_leaving_and_returning_to_a_conversation() {
    let mut app = with_a_loaded_quote();
    go_to_reply(&mut app); // records where the reader stood in the open chat
    assert_eq!(
        app.conversation.jumplist.depth(MOCK_CHAT),
        1,
        "a mark is behind the reader"
    );

    app.select_chat(1); // leave for Grace
    app.select_chat(0); // and return
    app.apply_latest(page(&[1, 2, 3])); // the return re-loads the window

    app.handle_key(press_ctrl('o'));

    assert_eq!(
        reading(&app),
        Some(2),
        "the mark taken before the switch is still behind them"
    );
}

/// One conversation's marks are not another's: a mark left in the chat the
/// reader walked away from is not visible in the one they walked into, so
/// `Ctrl-o` there has nothing to walk to.
#[test]
fn a_mark_in_one_conversation_is_not_visible_in_another() {
    let mut app = with_a_loaded_quote();
    go_to_reply(&mut app);
    assert_eq!(app.conversation.jumplist.depth(MOCK_CHAT), 1);

    app.select_chat(1); // Grace, whose id is the sample's next
    app.apply_latest(vec![stranger(20), stranger(21)]);
    let before = reading(&app);

    app.handle_key(press_ctrl('o'));

    assert_eq!(
        reading(&app),
        before,
        "there is nothing of the other chat's to walk to"
    );
    assert_eq!(app.pending_jump(), None, "and no page was asked for");
    assert_eq!(
        app.conversation.jumplist.depth(MOCK_CHAT + 1),
        0,
        "the other chat keeps no marks of its own here"
    );
}

/// The depth the configuration hands the application is the cap each
/// conversation's jumplist keeps, on both stacks.
#[test]
fn the_configured_jumplist_depth_bounds_each_conversation() {
    let mut app = App::mock();
    app.conversation = app.conversation.with_jumplist_depth(3);

    for id in 1..=10 {
        app.conversation.jumplist.record(MOCK_CHAT, id);
    }

    assert_eq!(
        app.conversation.jumplist.depth(MOCK_CHAT),
        3,
        "the depth from the configuration is the cap"
    );
}

/// An empty list — a sign-out, or a list that came back with no conversations
/// in it — is the one path that forgets the marks: there is nothing left for a
/// return to walk into, and a peer id can be reused by another account.
#[test]
fn an_empty_chat_list_forgets_every_mark() {
    let mut app = with_a_loaded_quote();
    go_to_reply(&mut app);
    assert_eq!(app.conversation.jumplist.depth(MOCK_CHAT), 1);

    app.set_chats(Vec::new());

    assert_eq!(
        app.conversation.jumplist.depth(MOCK_CHAT),
        0,
        "the marks went with the conversations"
    );
}

// ---- the :shortcode completion --------------------------------------

/// An application composing `draft`, which opens a completion if it names a
/// shortcode.
fn typing(draft: &str) -> App {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, draft);
    app
}

#[test]
fn a_shortcode_opens_the_completion() {
    let app = typing(":cr");

    let trigger = app.completion().expect("a completion is up");
    assert_eq!(trigger.query, "cr");
    assert_eq!(
        trigger.chosen().and_then(|emoji| emoji.shortcode()),
        Some("cry"),
        "the shortest prefix is the top candidate"
    );
}

#[test]
fn a_character_keeps_filtering_and_keeps_the_popup_open() {
    let app = typing(":cry");

    let trigger = app.completion().expect("a completion is up");
    assert!(
        trigger
            .candidates
            .iter()
            .all(|emoji| emoji.shortcode().is_some_and(|code| code.contains("cry"))),
        "a candidate is on the list without matching the query"
    );
}

/// `j` and `k` are letters, not candidate motion: binding them would make
/// `:joy` and `:jack_o_lantern` untypable, which is the feature refusing to
/// work.
#[test]
fn j_and_k_are_still_letters_while_the_popup_is_open() {
    // `k` after `:o` still matches (`ok_hand`), so the popup is up on both
    // sides of the key — the case where a candidate motion would be reached.
    let mut app = typing(":o");
    assert!(app.completion().is_some(), "`:o` opens it");

    app.handle_key(press(KeyCode::Char('k')));

    assert_eq!(app.input.line.text(), ":ok", "`k` went to the draft");
    let trigger = app.completion().expect("and the list keeps filtering");
    assert_eq!(trigger.query, "ok");
    assert_eq!(trigger.selected, 0, "and `k` did not move the candidate");

    // `j` is the same key one row over. What matters is that the letter
    // reached the draft rather than being taken as motion.
    let mut app = typing(":cr");
    app.handle_key(press(KeyCode::Char('j')));

    assert_eq!(app.input.line.text(), ":crj", "`j` went to the draft too");
}

#[test]
fn the_arrows_move_the_candidate_and_wrap_around_it() {
    let mut app = typing(":cry");
    assert_eq!(app.completion().expect("up").candidates.len(), 3);

    for _ in 0..3 {
        app.handle_key(press(KeyCode::Down));
    }
    assert_eq!(
        app.completion().expect("up").selected,
        0,
        "three downs over three candidates wrapped"
    );

    app.handle_key(press(KeyCode::Up));
    assert_eq!(app.completion().expect("up").selected, 2, "and up wrapped");
}

#[test]
fn the_arrows_are_caret_motions_again_once_it_is_closed() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "hello");
    app.handle_key(press_ctrl('j'));
    type_text(&mut app, ":cr");
    assert!(app.completion().is_some(), "there is one to close");

    app.handle_key(press(KeyCode::Esc));
    assert!(app.completion().is_none());

    app.handle_key(press(KeyCode::Up));

    assert_eq!(app.input.line.caret(), 3, "the arrow moved the caret");
    assert_eq!(
        app.input.line.laid_out(78).row,
        0,
        "to the first row of the draft, not to a candidate"
    );
}

#[test]
fn tab_accepts_the_candidate() {
    let mut app = typing(":cr");

    app.handle_key(press(KeyCode::Tab));

    assert_eq!(app.input.line.text(), "😢");
    assert_eq!(app.input.line.caret(), 4, "after the glyph");
    assert!(app.completion().is_none(), "and the popup is away");
}

/// Two presses fifty milliseconds apart are accept-then-send, which is what
/// a reader who typed `:cry` and mashed `Enter` wanted.
#[test]
fn enter_accepts_the_candidate_and_the_next_enter_sends() {
    let mut app = typing(":cry");

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.take_action(), None, "accepting did not send");
    assert_eq!(app.input.line.text(), "😢");
    assert_eq!(
        app.ui.focus,
        Focus::Input,
        "and the reader is still in the line"
    );

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.next_queued_send(),
        Some(crate::OutboxSend {
            chat_id: MOCK_CHAT,
            temp_id: -1,
            text: "😢".to_owned(),
            reply_to: None,
            failure: None,
            sending: false,
        })
    );
}

#[test]
fn escape_puts_the_completion_away_and_leaves_the_draft_alone() {
    let mut app = typing(":cry");

    app.handle_key(press(KeyCode::Esc));

    assert_eq!(app.input.line.text(), ":cry", "the words are the reader's");
    assert!(app.completion().is_none());
}

/// The popup's `Esc` is a third key in front of the line's own two-stage
/// `Esc`, and it does not shorten the rule.
#[test]
fn escape_twice_leaves_the_line_as_it_did_before() {
    let mut app = typing(":cry");

    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.ui.focus,
        Focus::Input,
        "the popup's escape only closes it"
    );
    assert!(app.completion().is_none());

    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.ui.focus,
        Focus::Input,
        "the line's own escape is still the first stage"
    );

    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "and the second stage leaves"
    );
}

#[test]
fn backspace_shortens_the_query_and_the_list_grows() {
    let mut app = typing(":cry");
    let before = app.completion().expect("up").candidates.len();

    app.handle_key(press(KeyCode::Backspace));

    let trigger = app.completion().expect("still open on a shorter query");
    assert_eq!(trigger.query, "cr");
    assert!(
        trigger.candidates.len() >= before,
        "{} < {before}",
        trigger.candidates.len()
    );
}

#[test]
fn a_newline_ends_the_shortcode() {
    let mut app = typing(":cry");

    app.handle_key(press_ctrl('j'));

    assert!(app.completion().is_none());
    assert_eq!(app.input.line.text(), ":cry\n");
}

#[test]
fn a_space_ends_the_shortcode() {
    let mut app = typing(":cry");

    app.handle_key(press(KeyCode::Char(' ')));

    assert!(app.completion().is_none(), "the query is now `cry `");
}

#[test]
fn leaving_the_line_puts_the_completion_away() {
    let mut app = typing(":cry");

    app.handle_key(press_ctrl('w'));

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert!(app.completion().is_none());
}

#[test]
fn a_command_line_never_completes() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char(':')));
    assert_eq!(app.input.line.purpose(), PromptKind::Command);

    type_text(&mut app, "cr");

    assert!(app.completion().is_none(), "a command is not a shortcode");
}

#[test]
fn a_search_line_never_completes() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('/')));
    assert_eq!(app.input.line.purpose(), PromptKind::Search);

    type_text(&mut app, "cr");

    assert!(app.completion().is_none(), "a search is not a shortcode");
}

/// The gate is `completes_shortcode`, not `Message`: a reply and an edit are
/// buffers too, and a reader answering either can name an emoji. The reaction
/// line is admitted by the new predicate without becoming a buffer.
#[test]
fn a_reply_and_an_edit_do_complete() {
    let mut reply = App::mock();
    reply.handle_key(press(KeyCode::Char('r')));
    assert_eq!(reply.input.line.purpose(), PromptKind::Reply);
    type_text(&mut reply, ":cr");
    assert!(reply.completion().is_some(), "a reply completes");

    // Only the reader's own messages can be edited, and the sample
    // conversation's newest is not one of them.
    let mut edit = App::mock();
    edit.handle_key(press(KeyCode::Char('k')));
    edit.handle_key(press(KeyCode::Char('e')));
    assert_eq!(edit.input.line.purpose(), PromptKind::Edit);
    type_text(&mut edit, ":cr");
    assert!(edit.completion().is_some(), "an edit completes");
}

/// An application with the reaction line open, holding `draft`.
fn typing_a_reaction(draft: &str) -> App {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('+')));
    assert_eq!(app.input.line.purpose(), PromptKind::React);
    type_text(&mut app, draft);
    app
}

#[test]
fn a_shortcode_on_the_reaction_line_opens_and_obeys_the_completion_keys() {
    let mut app = typing_a_reaction(":th");

    let trigger = app
        .completion()
        .expect("a completion is up on the reaction line");
    assert_eq!(trigger.query, "th");
    let count = trigger.candidates.len();
    assert!(count > 1, "there is a list to move through");

    app.handle_key(press(KeyCode::Down));
    assert_eq!(
        app.completion().expect("still up").selected,
        1,
        "down moves the candidate"
    );
    for _ in 1..count {
        app.handle_key(press(KeyCode::Down));
    }
    assert_eq!(
        app.completion().expect("still up").selected,
        0,
        "the selection wrapped"
    );

    app.handle_key(press(KeyCode::Esc));
    assert!(app.completion().is_none(), "Esc puts the popup away");
    assert_eq!(app.input.line.text(), ":th", "and keeps the words");
}

/// Accepting is one press; the glyph then waits for its own `Enter` to send it.
#[test]
fn accepting_on_the_reaction_line_writes_the_set_glyph_and_the_next_enter_sends() {
    let mut app = typing_a_reaction(":th");
    let expected = app
        .completion()
        .and_then(emoji::Trigger::chosen)
        .and_then(|chosen| crate::emoji::reaction_member(chosen.as_str()))
        .expect("the chosen candidate is a reaction")
        .to_owned();

    app.handle_key(press(KeyCode::Tab));

    assert_eq!(app.input.line.text(), expected);
    assert!(app.completion().is_none(), "the popup is away");
    assert_eq!(app.take_action(), None, "accepting did not send");

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::React {
            chat_id: MOCK_CHAT,
            message_id: 10,
            emoticon: Some(expected),
        })
    );
}

#[test]
fn the_reaction_line_offers_members_only_while_the_message_bar_offers_the_catalog() {
    let reactions = typing_a_reaction(":rocket");
    let offered: Vec<&'static emojis::Emoji> = reactions
        .completion()
        .map(|trigger| trigger.candidates.clone())
        .unwrap_or_default();

    assert!(
        offered
            .iter()
            .all(|emoji| crate::emoji::reaction_member(emoji.as_str()).is_some()),
        "a non-reaction was offered on the reaction line"
    );
    assert!(
        offered.iter().all(|emoji| emoji.as_str() != "🚀"),
        "🚀 is not a reaction"
    );

    let message = typing(":rocket");
    assert!(
        message
            .completion()
            .expect("the message bar completes")
            .candidates
            .iter()
            .any(|emoji| emoji.as_str() == "🚀"),
        "the message bar keeps the full catalog"
    );
}

// ---- the sign-in field through the command that opens it ---------------

/// `:signin` leaves the line holding the phone field, pre-filled, and keeps
/// the keys going there.
///
/// Driven through `run_command_line` rather than `begin_signin` on purpose:
/// the field was being emptied and unfocused by `submit`'s reset, which only
/// runs when the command is *run*, so a test that calls `begin_signin`
/// directly walks straight past the bug. The symptom it caused is the whole
/// surface locking: `handle_key` routes every key to `handle_signin` once
/// `signin` is up, and its `Conversation` arm has nothing to say about a
/// flow — so a wiped line also meant no digits and no `q`.
#[test]
fn the_signin_command_leaves_the_phone_field_open_and_typed_into() {
    let mut app = App::mock();
    run_command_line(&mut app, "signin");

    assert_eq!(app.signin_field(), Some(LoginField::Phone));
    assert_eq!(app.ui.focus, Focus::Input, "the field is what has the keys");
    assert_eq!(
        app.input.line.text(),
        "+44 7700 900142",
        "the number the configuration carries is still in the bar"
    );

    app.handle_key(press(KeyCode::Char('4')));

    assert_eq!(
        app.input.line.text(),
        "+44 7700 9001424",
        "a digit lands in the field rather than being swallowed"
    );
}

/// And the step after it: `login_advanced` opens the code field and the
/// focus with it, so the next thing the reader types is a code.
#[test]
fn the_code_step_after_the_phone_one_is_typed_into_too() {
    let mut app = App::mock();
    run_command_line(&mut app, "signin");
    app.login_advanced(
        domain::session::SessionState::AwaitingCode {
            phone: "+44 7700 900142".to_owned(),
        },
        None,
    );

    assert_eq!(app.signin_field(), Some(LoginField::Code));
    assert_eq!(app.ui.focus, Focus::Input);

    app.handle_key(press(KeyCode::Char('4')));

    assert_eq!(
        app.input.line.text(),
        "4",
        "the code is what they are typing"
    );
}

/// `Esc` at the phone step is `cancel`, which is what the hint calls it —
/// so it takes the flow down rather than pausing into an overlay that
/// swallows every key, `q` among them.
#[test]
fn escape_at_the_phone_step_takes_the_flow_down() {
    let mut app = App::mock();
    run_command_line(&mut app, "signin");
    assert!(app.signin().is_some(), "the flow is up to begin with");

    app.handle_key(press(KeyCode::Esc));

    assert!(app.signin().is_none(), "cancelled, not paused");
    assert_eq!(
        app.take_action(),
        Some(Action::LoginCancelled),
        "and the side holding the client is told, so a second-account flow can put the first back"
    );
    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "and the keys are ours again"
    );
    // The consequence of not doing this: a paused flow swallowed every key.
    app.handle_key(press(KeyCode::Char('q')));
    assert!(
        app.conversation.confirm.is_some(),
        "`q` asks to quit, so it reached the app"
    );
}

/// `Esc` at the code step is a *different* thing, and stays one: Telegram
/// has sent a code, so the step restarts at the phone and the status line
/// says what that cost. The reader asked to sign in, not to stop.
#[test]
fn escape_at_the_code_step_still_restarts_at_the_phone() {
    let mut app = App::mock();
    run_command_line(&mut app, "signin");
    app.login_advanced(
        domain::session::SessionState::AwaitingCode {
            phone: "+44 7700 900142".to_owned(),
        },
        None,
    );

    app.handle_key(press(KeyCode::Esc));

    assert!(app.signin().is_some(), "a code was sent, so the flow stays");
    assert_eq!(app.signin_field(), Some(LoginField::Phone));
    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(
        app.ui.status,
        "cancelling discards the code Telegram sent; ⏎ asks for a new one"
    );
}

// ---- the flow against a client, or the lack of one -------------------

/// A `⏎` with no client up reports itself instead of claiming to be in
/// flight.
///
/// The flag is the whole subject: with nothing to carry the request, a
/// `waiting` of `true` is a panel saying "Checking…" for an answer that is
/// never coming, and the guard behind it then swallows every later `⏎` as a
/// second press. So nothing is queued, the draft stays, and the sentence is
/// what the key earns.
#[test]
fn a_signin_with_no_client_reports_rather_than_waits() {
    let mut app = App::mock();
    app.set_client_available(false);
    run_command_line(&mut app, "signin");
    type_text(&mut app, "7");
    let draft = app.input.line.text().to_owned();

    app.handle_key(press(KeyCode::Enter));

    assert!(
        !app.signin()
            .and_then(SignIn::flow)
            .expect("the flow is up")
            .waiting,
        "nothing is on its way, so nothing is in flight"
    );
    assert!(
        app.take_action().is_none(),
        "and nothing was queued: a login fired by a client arriving later \
         is an attempt nobody asked for"
    );
    assert_eq!(app.input.line.text(), draft, "the draft is the reader's");
    assert_eq!(app.ui.focus, Focus::Input, "and the field keeps the keys");
    assert_eq!(app.ui.status, "not connected yet — the client is not up");
}

/// With a client up the same key is the request it always was: queued, and
/// the flow told a request is on its way.
#[test]
fn a_signin_with_a_client_queues_and_waits() {
    let mut app = App::mock();
    app.set_client_available(true);
    run_command_line(&mut app, "signin");

    app.handle_key(press(KeyCode::Enter));

    assert!(
        matches!(app.take_action(), Some(Action::Login { .. })),
        "a client is there to carry it"
    );
    assert!(
        app.signin()
            .and_then(SignIn::flow)
            .expect("the flow is up")
            .waiting,
        "and the panel may say so"
    );
}

/// Losing the client takes the flow out of the wait, rather than leaving a
/// flag that outlived the thing it was about.
#[test]
fn losing_the_client_ends_the_wait() {
    let mut app = App::mock();
    app.set_client_available(true);
    run_command_line(&mut app, "signin");
    app.handle_key(press(KeyCode::Enter));
    app.take_action();

    app.set_client_available(false);

    assert!(
        !app.signin()
            .and_then(SignIn::flow)
            .expect("the flow is up")
            .waiting,
        "no client, no in-flight request"
    );
}

// ---- finding a person to start a conversation with --------------------

/// A person a user search offered.
fn candidate(user_id: i64) -> UserCandidate {
    UserCandidate {
        user_id,
        display_name: format!("user-{user_id}"),
        username: Some(format!("user{user_id}")),
    }
}

/// Runs `/`-on-the-chat-list and submits `query`, leaving the search open.
fn start_user_search(app: &mut App, query: &str) {
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Char('/')));
    type_text(app, query);
    app.handle_key(press(KeyCode::Enter));
}

/// `/` on the chat list opens the new-conversation query, not the message
/// search: the two are different questions and must not share a prompt.
#[test]
fn p_on_the_chat_list_asks_to_pin_the_highlighted_chat() {
    let mut app = on_the_chat_list();
    app.handle_key(press(KeyCode::Char('j')));
    let chat = app.list.list.chats[app.list.selected_chat].id;

    app.handle_key(press(KeyCode::Char('p')));

    assert_eq!(
        app.take_action(),
        Some(Action::TogglePin {
            chat_id: chat,
            pinned: true,
        })
    );
    assert_eq!(app.take_action(), None, "an action is taken once");
}

#[test]
fn p_without_a_client_flashes_and_queues_nothing() {
    let mut app = on_the_chat_list();
    app.set_client_available(false);

    app.handle_key(press(KeyCode::Char('p')));

    assert_eq!(
        app.take_action(),
        None,
        "nothing waits for a client to come up"
    );
    assert_eq!(
        app.status_text(),
        "not connected yet — the client is not up"
    );
}

#[test]
fn an_accepted_pin_moves_the_chat_and_the_highlight_stays_on_it() {
    let mut app = on_the_chat_list();
    app.handle_key(press(KeyCode::Char('j')));
    let chat = app.list.list.chats[1].id;

    app.set_pinned(chat, true);

    assert_eq!(app.list.list.chats[0].id, chat);
    assert_eq!(app.list.selected_chat, 0, "the highlight followed the chat");

    let second = app.list.list.chats[2].id;
    app.set_pinned(second, true);
    assert_eq!(
        app.list.list.chats[0].id, second,
        "a new pin leads the block"
    );
    assert_eq!(app.list.list.chats[1].id, chat);
}

#[test]
fn a_slash_on_the_chat_list_opens_the_new_chat_prompt() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('h')));
    assert_eq!(app.ui.focus, Focus::ChatList, "the list has the keys");

    app.handle_key(press(KeyCode::Char('/')));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::NewChat);
    assert_eq!(app.prompt_prefix(), "/", "it reads as a query");
    assert!(
        !app.input.line.purpose().is_buffer(),
        "one line, insert only"
    );
}

/// The conversation's own `/` is unchanged: it still searches the window.
#[test]
fn a_slash_on_the_conversation_still_opens_the_message_search() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('/')));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::Search);
}

/// Letters that are list keys on the overlay must still type into the query
/// while the prompt has the focus.
#[test]
fn j_and_k_type_into_the_new_chat_query() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Char('/')));

    type_text(&mut app, "jk");

    assert_eq!(app.input.line.text(), "jk", "the letters are the reader's");
}

/// Submitting queues one lookup and nothing else: the network is the
/// caller's, and `tui` does not reach it.
#[test]
fn submitting_a_new_chat_query_queues_exactly_one_lookup() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Char('/')));
    type_text(&mut app, "  ada  ");

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::ResolveUser {
            query: "ada".to_owned()
        }),
        "the query is trimmed on its way out"
    );
    assert_eq!(app.take_action(), None, "an action is taken once");
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert!(
        app.input.line.is_empty(),
        "the prompt has given up its query"
    );
    assert!(app.user_search().is_active(), "and the search is on show");
    assert_eq!(app.user_search().query(), Some("ada"));
}

/// An empty query is a lookup like any other: it asks the server for the
/// reader's most-contacted people, and the search is on show while it runs.
#[test]
fn submitting_an_empty_new_chat_query_looks_up_the_top_people() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Char('/')));

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::ResolveUser {
            query: String::new()
        }),
        "the empty query is asked, not refused"
    );
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert!(app.user_search().is_active(), "and the search is on show");
    assert_eq!(app.user_search().query(), Some(""));
    assert!(
        app.status_text().contains("searching"),
        "{}",
        app.status_text()
    );
}

/// `:new` opens the same prompt with the query already in it, and the line
/// keeps the keys: the submit reset must not wipe what the reader came to
/// type into.
#[test]
fn the_new_command_leaves_the_query_line_open_and_typed_into() {
    let mut app = App::mock();
    run_command_line(&mut app, "new ada");

    assert_eq!(app.input.line.purpose(), PromptKind::NewChat);
    assert_eq!(app.ui.focus, Focus::Input, "the line keeps the keys");
    assert_eq!(app.input.line.text(), "ada", "the query is pre-filled");

    app.handle_key(press(KeyCode::Char(' ')));
    assert_eq!(app.input.line.text(), "ada ", "and typing continues in it");
}

/// The status line names the query and the count while an answer is in
/// flight, after it lands, and when it fails.
#[test]
fn the_status_line_names_the_user_search_through_every_state() {
    let mut app = App::mock();
    start_user_search(&mut app, "ada");
    assert_eq!(app.status_text(), "/ada — searching…");

    assert!(app.apply_users("ada", vec![candidate(1), candidate(2)]));
    assert_eq!(app.status_text(), "/ada — 2 candidates");

    assert!(app.fail_users("ada", "flood wait".to_owned()));
    assert_eq!(
        app.status_text(),
        "/ada — 2 candidates (search failed: flood wait)"
    );
}

/// A user search outranks the conversation's own, the rank the design gives
/// it: the wider question wins while both are live.
#[test]
fn the_user_search_label_outranks_the_message_search_label() {
    let mut app = App::mock();
    start_user_search(&mut app, "ada");
    assert!(app.apply_users("ada", vec![candidate(1)]));

    // A conversation search, so both states are live at once.
    app.handle_key(press(KeyCode::Char('/')));
    type_text(&mut app, "the");
    app.handle_key(press(KeyCode::Enter));
    assert!(app.search().is_active(), "the message search is running");

    assert_eq!(app.status_text(), "/ada — 1 candidate");
}

/// A result for a query the reader has replaced is dropped, the same
/// discipline the message search's server pass gets.
#[test]
fn a_user_result_for_a_replaced_query_is_refused() {
    let mut app = App::mock();
    start_user_search(&mut app, "bar");

    assert!(!app.apply_users("foo", vec![candidate(2)]));
    assert!(!app.fail_users("foo", "too late".to_owned()));
    assert_eq!(app.user_search().query(), Some("bar"));
}

/// The arrows and `j`/`k` walk the list while it is open, and it wraps at
/// both ends.
#[test]
fn the_user_search_selection_wraps_in_both_directions() {
    let mut app = App::mock();
    start_user_search(&mut app, "x");
    assert!(app.apply_users("x", vec![candidate(1), candidate(2), candidate(3)]));

    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(app.user_search().selected(), 1, "`j` moves the list down");
    app.handle_key(press(KeyCode::Down));
    assert_eq!(app.user_search().selected(), 2);
    app.handle_key(press(KeyCode::Down));
    assert_eq!(
        app.user_search().selected(),
        0,
        "and the last wraps to the first"
    );
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(
        app.user_search().selected(),
        2,
        "`k` wraps back the other way"
    );
}

/// `Esc` puts the list away and forgets it, so the next search starts from
/// nothing rather than under the last one's results.
#[test]
fn escape_clears_the_user_search_overlay() {
    let mut app = App::mock();
    start_user_search(&mut app, "x");
    assert!(app.apply_users("x", vec![candidate(1)]));

    app.handle_key(press(KeyCode::Esc));

    assert!(!app.user_search().is_active());
    assert_eq!(app.user_search().candidates().len(), 0);
}

/// Accepting a person the list already holds focuses that chat rather than
/// opening a second one.
#[test]
fn accepting_a_candidate_that_is_already_a_chat_focuses_it() {
    let mut app = App::mock();
    let before = app.chats().len();
    start_user_search(&mut app, "ada");
    assert!(app.apply_users("ada", vec![candidate(MOCK_CHAT)]));

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.current_chat_id(), MOCK_CHAT);
    assert_eq!(app.chats().len(), before, "no duplicate chat was made");
    assert!(!app.user_search().is_active(), "and the list is put away");
}

/// Accepting a person the list does not hold lists them once and opens the
/// conversation on them — the new-chat path, not a duplicate.
#[test]
fn accepting_a_candidate_that_is_not_a_chat_lists_and_opens_them() {
    let mut app = App::mock();
    // A pinned chat leads the list, so the first unpinned row is the second.
    app.set_pinned(MOCK_CHAT, true);
    let before = app.chats().len();
    let first_unpinned = app
        .chats()
        .iter()
        .position(|chat| !chat.pinned)
        .expect("the list has an unpinned chat");
    let person = candidate(MOCK_CHAT + 99);
    start_user_search(&mut app, "ada");
    assert!(app.apply_users("ada", vec![person.clone()]));

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.chats()
            .iter()
            .position(|chat| chat.id == person.user_id),
        Some(first_unpinned),
        "the new chat takes the first unpinned row, under the pins"
    );
    assert!(app.chats()[0].pinned, "and the pin stays on top");

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.current_chat_id(), person.user_id, "their chat is open");
    assert_eq!(app.chats().len(), before + 1, "and listed exactly once");
    assert!(
        app.chats().iter().any(|chat| chat.id == person.user_id),
        "the listed chat is them"
    );
    assert!(!app.user_search().is_active(), "and the list is put away");
}

/// The overlay's rows read as the design model ranks them — closest match,
/// then no conversation first, then by name — whatever order the server
/// answered in.
#[test]
fn the_new_chat_row_order_matches_the_model() {
    let mut app = App::mock();
    let person = |user_id: i64, display_name: &str, username: &str| UserCandidate {
        user_id,
        display_name: display_name.to_owned(),
        username: Some(username.to_owned()),
    };
    let existing = person(MOCK_CHAT, "Adaline Poe", "ada");
    let closest = person(MOCK_CHAT + 900, "Ada Byron", "abyron");
    let looser = person(MOCK_CHAT + 901, "Grace Ada", "hopper");

    start_user_search(&mut app, "ada");
    assert!(app.apply_users(
        "ada",
        vec![existing.clone(), looser.clone(), closest.clone()]
    ));

    let rows = frame_rows(&app);
    let closest_row = row_of(&rows, "Ada Byron").expect("the prefix match is drawn");
    let looser_row = row_of(&rows, "Grace Ada").expect("the substring match is drawn");
    let existing_row = row_of(&rows, "Adaline Poe").expect("the person with a chat is drawn");

    assert!(
        closest_row < looser_row && looser_row < existing_row,
        "a new closer match leads, and the existing conversation sorts last: {rows:#?}"
    );
    assert_eq!(
        app.user_search()
            .candidates()
            .iter()
            .map(|candidate| candidate.user_id)
            .collect::<Vec<_>>(),
        vec![closest.user_id, looser.user_id, existing.user_id],
        "and the state holds that order, not just the frame"
    );
}

// ---- the open draft --------------------------------------------------

/// Types `text` into the open conversation's line, and leaves it the way the
/// reader does: `Esc` to normal mode, and `Esc` again back to the conversation.
fn draft_then_leave(app: &mut App, text: &str) {
    app.handle_key(press(KeyCode::Char('i')));
    type_text(app, text);
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "and the words stay in the line"
    );
}

/// Whether the layout's last entry is the draft.
fn drafted(app: &App) -> bool {
    app.row_layout()
        .last()
        .is_some_and(|span| span.kind == RowKind::Draft)
}

/// The slice the panel is given for every cursor and budget the tests try.
fn slices_of(app: &mut App) -> Vec<rows::Slice> {
    let mut slices = Vec::new();
    for cursor in 0..app.conversation.conversation.window.len() {
        app.conversation.vim.set_cursor(cursor);
        let layout = app.row_layout();
        for budget in 1..=8 {
            slices.push(app.viewport(&layout, budget));
        }
    }
    slices
}

/// An empty line has no row, and a line with words has one trailing row for
/// them, after every message, and counts nothing of it.
#[test]
fn a_draft_is_a_trailing_row_only_while_the_line_has_words() {
    let mut app = App::mock();
    app.record_body(53);
    let before = app.row_layout();
    assert!(!drafted(&app), "an empty line is no row");

    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "on its way");
    let layout = app.row_layout();
    let draft = layout.last().expect("the draft is laid out");

    assert_eq!(draft.kind, RowKind::Draft);
    assert_eq!(draft.message_id, None, "and names no message");
    assert_eq!(draft.first, rows::total_rows(&before), "after the last row");
    assert_eq!(draft.len, 1);
    assert_eq!(draft.text, 0.."on its way".len(), "over the words it shows");
    assert_eq!(
        &layout[..layout.len() - 1],
        &before[..],
        "every other entry is as it was"
    );

    app.input.line.clear();
    assert_eq!(app.row_layout(), before, "and cleared, it is gone");
}

/// A `:` command is not a draft, whatever is typed into it.
#[test]
fn a_command_being_typed_is_not_a_draft() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char(':')));
    type_text(&mut app, "quit");

    assert_eq!(app.input.line.purpose(), PromptKind::Command);
    assert!(!drafted(&app));
}

/// A draft wraps at the panel's width less the `[you|draft] ` it is drawn
/// behind: thirty characters fit a 40-column panel on their own, and not beside
/// their name.
#[test]
fn a_draft_wraps_at_the_panel_width_less_its_name() {
    let mut app = App::mock();
    app.record_body(40);
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, &"x".repeat(30));

    let draft = app.row_layout().last().expect("the draft is laid out").len;

    assert_eq!(
        draft, 2,
        "28 columns beside the name, and the rest below it"
    );
}

/// The draft is drawn, and no count sees it: the total, a message at a row past
/// the messages, and the number of entries are all what they are without it.
#[test]
fn a_draft_is_in_no_count_while_it_is_on_screen() {
    let mut app = App::mock();
    app.record_body(53);
    let without = app.row_layout();
    let total = rows::total_rows(&without);

    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, &"y".repeat(150));
    let with = app.row_layout();

    assert_eq!(with.len(), without.len() + 1, "one entry more");
    assert!(with.last().is_some_and(|span| span.len > 1));
    assert_eq!(
        rows::total_rows(&with),
        total,
        "and the rows it spans are not in the total"
    );
    assert_eq!(rows::message_at_row(&with, total), None);
    assert_eq!(rows::message_at_row_moving(&with, total, true), None);
}

/// The slice the panel is given is the same for every cursor and budget with a
/// draft as without one: the draft is drawn below it and is not in what it
/// shows, its total, or its scrollbar.
#[test]
fn the_slice_is_the_same_with_a_draft_as_without_one() {
    let mut app = App::mock();
    app.record_body(53);
    let without = slices_of(&mut app);

    draft_then_leave(&mut app, &"y".repeat(150));
    assert!(drafted(&app), "the draft is there to be ignored");

    assert_eq!(slices_of(&mut app), without);
}

/// The fetch triggers and the cursor's place in the window are what they are
/// without the draft, for every cursor the window has.
#[test]
fn the_fetch_margins_are_the_same_with_a_draft_as_without_one() {
    let mut app = App::mock();
    app.record_body(53);
    app.apply_latest(tall_page(10));
    let measure = |app: &mut App| -> Vec<(usize, usize, bool, bool, bool)> {
        (0..app.conversation.conversation.window.len())
            .map(|cursor| {
                app.conversation.vim.set_cursor(cursor);
                (
                    app.cursor_extent().0,
                    app.cursor_extent().1,
                    app.near_the_end(),
                    app.wants_older(),
                    app.wants_newer(),
                )
            })
            .collect()
    };
    let without = measure(&mut app);

    draft_then_leave(&mut app, "a draft that is only a little");
    assert!(drafted(&app));

    assert_eq!(measure(&mut app), without);
}

/// A page down and a page up land on the same messages with a draft as without
/// one, and never on the draft.
#[test]
fn a_page_lands_on_the_same_messages_with_a_draft_as_without_one() {
    let mut landings = Vec::new();

    for drafting in [false, true] {
        let mut app = App::mock();
        app.record_body(53);
        app.record_rows(4);
        if drafting {
            draft_then_leave(&mut app, &"draft ".repeat(20));
            assert!(drafted(&app));
        }
        go_to_top(&mut app);

        let mut cursors = Vec::new();
        for _ in 0..4 {
            app.handle_key(press_ctrl('d'));
            cursors.push(app.conversation.vim.cursor());
        }
        for _ in 0..2 {
            app.handle_key(press_ctrl('u'));
            cursors.push(app.conversation.vim.cursor());
        }
        landings.push(cursors);
    }

    assert_eq!(landings[0], landings[1]);
}

/// In follow mode a conversation taller than the panel gives the messages every
/// row it has, so the draft's rows come out of the panel first: the messages are
/// given what the draft leaves, and the draft is the rows below them. No count
/// moves for it.
#[test]
fn a_draft_takes_its_rows_from_the_panel_before_the_messages_do() {
    let mut app = App::mock();
    app.record_body(53);
    app.apply_latest(tall_page(10));
    let height = 8;
    let without = app.row_layout();
    let total = rows::total_rows(&without);
    assert!(total > height, "the conversation is taller than the panel");
    assert_eq!(
        app.reserved(&without, height).below(),
        0,
        "and with no draft nothing is reserved below the messages"
    );

    draft_then_leave(&mut app, &"x".repeat(150));
    assert!(
        app.conversation.conversation.auto_follow(),
        "still following"
    );
    let layout = app.row_layout();
    let draft = layout.last().expect("the draft is laid out").len;
    assert!(draft < height - 1, "a few rows, well under the cap");

    let reserved = app.reserved(&layout, height);
    assert_eq!(reserved.draft, draft, "the draft's rows are reserved");
    assert_eq!(reserved.below(), draft, "and they are the rows below");

    let view = app.viewport(&layout, height - reserved.above() - reserved.below());
    assert_eq!(view.budget + draft, height, "the messages get what is left");
    assert_eq!(
        view.rows, view.budget,
        "and fill it, the conversation being taller"
    );
    assert_eq!(view.total, total, "the total is the one without the draft");
}

/// A draft taller than the panel is cut back to every row but one, so the
/// messages keep a row of their own however long the draft is.
#[test]
fn a_draft_taller_than_the_panel_leaves_the_messages_one_row() {
    let mut app = App::mock();
    app.record_body(53);
    app.apply_latest(tall_page(10));
    let height = 6;

    draft_then_leave(&mut app, &"x".repeat(600));
    let layout = app.row_layout();
    let draft = layout.last().expect("the draft is laid out").len;
    assert!(draft > height, "taller than the panel");

    let reserved = app.reserved(&layout, height);
    assert_eq!(reserved.draft, height - 1, "every row of the panel but one");

    let view = app.viewport(&layout, height - reserved.below());
    assert_eq!(view.budget, 1, "and one is left for the messages");
    assert_eq!(view.rows, 1);
}

/// Scrolled up, the draft would be drawn under an older message, so it is not
/// drawn at all: it reserves no rows below the messages, and the messages have
/// the whole panel.
#[test]
fn a_draft_reserves_nothing_while_scrolled_up() {
    let mut app = App::mock();
    app.record_body(53);
    app.apply_latest(tall_page(10));
    let height = 8;

    draft_then_leave(&mut app, "see you there");
    go_to_top(&mut app);
    assert!(
        !app.conversation.conversation.auto_follow(),
        "the reader is scrolled up"
    );
    let layout = app.row_layout();
    assert!(drafted(&app), "the draft is still there, only not shown");

    let reserved = app.reserved(&layout, height);
    assert_eq!(reserved.draft, 0, "no rows for the draft");
    assert_eq!(reserved.below(), 0, "and none below the messages");

    let view = app.viewport(&layout, height - reserved.above() - reserved.below());
    assert_eq!(view.budget, height, "the messages get the full panel");
}

/// A peer's presence arriving is news for the title and the card, and for nothing
/// the reader is looking at: the cursor, a visual selection and a search all stay
/// where the reader left them, and a repeat of the same report redraws nothing.
#[test]
fn a_presence_update_leaves_the_cursor_selection_and_search_alone() {
    let mut app = App::mock();
    run_search_line(&mut app, "benchmarks");
    app.handle_key(press(KeyCode::Char('v')));
    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(app.ui.mode, Mode::Visual, "a selection is running");

    let before = (
        app.conversation.vim.cursor(),
        app.ui.mode,
        app.search_query().map(str::to_owned),
        app.conversation.conversation.window.len(),
        reading(&app),
    );

    let online = UpdateEvent::PeerStatus {
        chat_id: MOCK_CHAT,
        presence: domain::presence::Presence::Online,
    };
    assert!(app.apply_update(&online), "a new presence is a redraw");
    assert_eq!(
        app.peer_presence(MOCK_CHAT),
        Some(domain::presence::Presence::Online),
        "and the open view holds it"
    );
    assert_eq!(
        (
            app.conversation.vim.cursor(),
            app.ui.mode,
            app.search_query().map(str::to_owned),
            app.conversation.conversation.window.len(),
            reading(&app),
        ),
        before,
        "and the reader's place, selection and search did not move"
    );
    assert!(
        !app.apply_update(&online),
        "the same presence again changes nothing on screen"
    );
}

/// `j` from the newest message moves the cursor onto the open draft's row, one
/// past the last message, and the cursor names no message there. Following is
/// kept, so the row stays drawn and reserves its rows.
#[test]
fn j_from_the_last_message_lands_on_the_open_draft() {
    let mut app = App::mock();
    app.record_body(53);
    draft_then_leave(&mut app, "see you there");
    let last = app.conversation.conversation.window.len() - 1;
    app.conversation.vim.set_cursor(last);

    app.handle_key(press(KeyCode::Char('j')));

    assert_eq!(
        app.conversation.vim.cursor(),
        last + 1,
        "one past the last message"
    );
    assert!(app.conversation.cursor_message().is_none(), "on no message");
    assert!(
        app.conversation.conversation.auto_follow(),
        "and following is kept"
    );
    let layout = app.row_layout();
    assert!(
        app.reserved(&layout, 24).draft > 0,
        "so the row the cursor is on is drawn"
    );
}

/// `k` from the draft's row returns the cursor to the newest message, and a
/// further `k` walks up as it always has.
#[test]
fn k_from_the_draft_row_returns_to_the_last_message() {
    let mut app = App::mock();
    app.record_body(53);
    draft_then_leave(&mut app, "see you there");
    let last = app.conversation.conversation.window.len() - 1;
    app.conversation.vim.set_cursor(last);
    app.handle_key(press(KeyCode::Char('j')));

    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(
        app.conversation.vim.cursor(),
        last,
        "back on the last message"
    );
    assert!(app.conversation.cursor_message().is_some());

    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(app.conversation.vim.cursor(), last - 1, "and up as usual");
}

/// With no draft the motion is the messages' alone: `j` stops at the newest
/// message and never reaches a row past it.
#[test]
fn with_no_draft_j_stops_at_the_last_message() {
    let mut app = App::mock();
    app.record_body(53);
    assert!(!drafted(&app), "an empty line is no row");
    let last = app.conversation.conversation.window.len() - 1;
    app.conversation.vim.set_cursor(last);

    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(
        app.conversation.vim.cursor(),
        last,
        "j does not move past it"
    );

    app.handle_key(press(KeyCode::Char('k')));
    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(app.conversation.vim.cursor(), last, "and back down to it");
}

/// `i` on the draft's row enters Insert on the draft itself: the line still
/// holds the words, and the caret is in it, so resuming is one key.
#[test]
fn i_on_the_draft_row_resumes_the_draft_in_insert() {
    let mut app = App::mock();
    app.record_body(53);
    draft_then_leave(&mut app, "see you there");
    let last = app.conversation.conversation.window.len() - 1;
    app.conversation.vim.set_cursor(last);
    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(
        app.conversation.vim.cursor(),
        last + 1,
        "on the draft's row"
    );

    app.handle_key(press(KeyCode::Char('i')));

    assert_eq!(app.ui.focus, Focus::Input, "the line has the focus");
    assert_eq!(
        app.input.line.text(),
        "see you there",
        "with the draft pre-loaded"
    );
    assert_eq!(
        app.input.line.caret(),
        "see you there".len(),
        "caret at end"
    );
    type_text(&mut app, "!");
    assert_eq!(
        app.input.line.text(),
        "see you there!",
        "and typing lands: Insert"
    );
}

/// `i` on a message, not the draft's row, still opens the line with the draft
/// kept in it.
#[test]
fn i_on_a_message_keeps_the_draft() {
    let mut app = App::mock();
    app.record_body(53);
    draft_then_leave(&mut app, "see you there");
    let last = app.conversation.conversation.window.len() - 1;
    app.conversation.vim.set_cursor(last);

    app.handle_key(press(KeyCode::Char('i')));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.text(), "see you there");
}

/// `a` on the draft's row is unchanged: it opens the same line with the same
/// words, so only `i` is the resume key (open question Q1).
#[test]
fn a_on_the_draft_row_opens_the_same_draft() {
    let mut app = App::mock();
    app.record_body(53);
    draft_then_leave(&mut app, "see you there");
    let last = app.conversation.conversation.window.len() - 1;
    app.conversation.vim.set_cursor(last);
    app.handle_key(press(KeyCode::Char('j')));

    app.handle_key(press(KeyCode::Char('a')));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.text(), "see you there");
}

// ---- `o`, the media on the cursor message --------------------------------

/// A message of the sample conversation that carries `media`.
fn with_media(id: i64, text: &'static str, media: domain::message::MediaKind) -> Message {
    Message {
        media: Some(media),
        ..message(id, text)
    }
}

/// Space on a voice message queues its play, and a second Space queues the same
/// action again: the app decides between pausing and resuming.
#[test]
fn space_on_a_voice_message_queues_the_toggle_each_press() {
    let mut app = App::mock();
    app.apply_latest(vec![
        message(1, "text"),
        with_media(2, "", domain::message::MediaKind::Voice),
        message(3, "text"),
    ]);
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(
        reading(&app),
        Some(2),
        "the voice message is under the cursor"
    );

    key(&mut app, ' ');
    key(&mut app, ' ');

    let toggle = Action::TogglePlayback {
        chat_id: MOCK_CHAT,
        message_id: 2,
    };
    assert_eq!(app.take_action(), Some(toggle.clone()));
    assert_eq!(app.take_action(), Some(toggle));
    assert_eq!(app.take_action(), None);
}

/// Switching conversation drops the playback record: the bar belongs to the
/// conversation on show.
#[test]
fn switching_conversation_clears_the_playback_record() {
    let mut app = App::mock();
    app.select_chat(1);
    app.conversation
        .playback
        .set(crate::state::playback::NowPlaying {
            message_id: 2,
            position: std::time::Duration::from_secs(1),
            total: None,
            paused: false,
        });

    app.select_chat(0);

    assert_eq!(app.conversation.playback.current(), None);
}

/// The 80x24 frame row that carries a voice note's placeholder, with `now` as the
/// playback record (or none).
fn voice_row(now: Option<crate::state::playback::NowPlaying>) -> String {
    let mut app = App::mock();
    app.apply_latest(vec![with_media(2, "", domain::message::MediaKind::Voice)]);
    if let Some(now) = now {
        app.conversation.playback.set(now);
    }
    frame_rows(&app)
        .into_iter()
        .find(|row| row.contains("[voice]"))
        .unwrap_or_else(|| panic!("no voice row drawn"))
}

fn playing(message_id: i64, paused: bool) -> crate::state::playback::NowPlaying {
    crate::state::playback::NowPlaying {
        message_id,
        position: std::time::Duration::from_secs(12),
        total: Some(std::time::Duration::from_secs(24)),
        paused,
    }
}

/// Playing: the bar, both clocks and the play mark sit beside the placeholder.
#[test]
fn a_playing_voice_row_draws_the_bar_clocks_and_play_mark() {
    let row = voice_row(Some(playing(2, false)));
    assert!(row.contains("[voice]"), "{row}");
    assert!(row.contains("[voice ▸ ▍▍▍▍▁▁▁▁ 0:12/0:24]"), "{row}");
}

/// Paused: the same bar frozen, with the pause mark.
#[test]
fn a_paused_voice_row_draws_the_pause_mark() {
    let row = voice_row(Some(playing(2, true)));
    assert!(row.contains("[voice ‖ ▍▍▍▍▁▁▁▁ 0:12/0:24]"), "{row}");
}

/// Inactive, and a note playing under another message, draw the bare label only.
#[test]
fn an_inactive_voice_row_is_unchanged() {
    for now in [None, Some(playing(7, false))] {
        let row = voice_row(now);
        assert!(!row.contains("0:"), "{row}");
        assert!(
            !row.contains('▍') && !row.contains('▸') && !row.contains('‖'),
            "{row}"
        );
    }
}

/// Space on text, or on media that is not a voice note, queues nothing.
#[test]
fn space_on_text_or_other_media_queues_nothing() {
    let mut app = App::mock();
    app.apply_latest(vec![
        message(1, "text"),
        with_media(2, "", domain::message::MediaKind::Photo),
        with_media(3, "", domain::message::MediaKind::Video),
    ]);

    for id in [3, 2, 1] {
        assert_eq!(reading(&app), Some(id));
        key(&mut app, ' ');
        assert_eq!(app.take_action(), None, "message {id}");
        app.handle_key(press(KeyCode::Char('k')));
    }
}

/// `o` on a message with media queues one open, carrying the cursor
/// message's conversation and identifier, and nothing else.
#[test]
fn o_on_a_media_message_queues_its_open() {
    let mut app = App::mock();
    app.apply_latest(vec![
        message(1, "text"),
        with_media(2, "", domain::message::MediaKind::Photo),
        message(3, "text"),
    ]);
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(
        reading(&app),
        Some(2),
        "the media message is under the cursor"
    );

    key(&mut app, 'o');

    assert_eq!(
        app.take_action(),
        Some(Action::OpenMedia {
            chat_id: MOCK_CHAT,
            message_id: 2,
        })
    );
    assert_eq!(app.take_action(), None, "one open, not two");
}

/// A caption does not stop a photo from opening: the media is what is asked
/// for, and the text is only shown beside it.
#[test]
fn o_on_a_captioned_media_message_still_queues_its_open() {
    let mut app = App::mock();
    app.apply_latest(vec![with_media(
        1,
        "a caption",
        domain::message::MediaKind::Video,
    )]);

    key(&mut app, 'o');

    assert_eq!(
        app.take_action(),
        Some(Action::OpenMedia {
            chat_id: MOCK_CHAT,
            message_id: 1,
        })
    );
}

/// An animated sticker has no inline picture but it still has a file, so `o`
/// queues its open exactly like any other media message.
#[test]
fn o_on_an_animated_sticker_queues_its_open() {
    let mut app = App::mock();
    app.apply_latest(vec![with_media(
        1,
        "",
        domain::message::MediaKind::AnimatedSticker,
    )]);

    key(&mut app, 'o');

    assert_eq!(
        app.take_action(),
        Some(Action::OpenMedia {
            chat_id: MOCK_CHAT,
            message_id: 1,
        })
    );
}

/// A download in flight draws its percentage on the message's row, inside the
/// placeholder's own brackets; with no declared size it says the megabytes so far.
#[test]
fn an_in_flight_download_draws_its_progress_on_the_row() {
    let mut app = App::mock();
    app.apply_latest(vec![with_media(2, "", domain::message::MediaKind::Photo)]);

    app.conversation.downloads.start(MOCK_CHAT, 2);
    app.conversation
        .downloads
        .progress(MOCK_CHAT, 2, 42, Some(100));
    let message = app.conversation.conversation.message(2).expect("on show");
    assert_eq!(
        crate::rows::status_suffix(&app, message).as_deref(),
        Some("[image… 42%]")
    );

    app.conversation
        .downloads
        .progress(MOCK_CHAT, 2, 2_097_152, None);
    let message = app.conversation.conversation.message(2).expect("on show");
    assert_eq!(
        crate::rows::status_suffix(&app, message).as_deref(),
        Some("[image… 2.0 MB]")
    );
}

/// A failed download draws its reason; a cancelled one, which is forgotten,
/// draws nothing and the placeholder is left as it was.
#[test]
fn a_failed_download_draws_its_reason_and_a_forgotten_one_draws_nothing() {
    let mut app = App::mock();
    app.apply_latest(vec![with_media(2, "", domain::message::MediaKind::Photo)]);

    app.conversation
        .downloads
        .fail(MOCK_CHAT, 2, "no route".to_owned());
    let message = app.conversation.conversation.message(2).expect("on show");
    assert_eq!(
        crate::rows::status_suffix(&app, message).as_deref(),
        Some("[failed: no route] (o retries)")
    );

    app.conversation.downloads.forget(MOCK_CHAT, 2);
    let message = app.conversation.conversation.message(2).expect("on show");
    assert_eq!(crate::rows::status_suffix(&app, message), None);
}

/// On a row too narrow for the whole token, the reason survives and the hint is
/// what the right edge cuts.
#[test]
fn a_narrow_row_keeps_the_failure_reason_and_cuts_the_retry_hint() {
    let mut app = App::mock();
    app.apply_latest(vec![with_media(2, "", domain::message::MediaKind::Photo)]);
    app.conversation
        .downloads
        .fail(MOCK_CHAT, 2, "connection reset by peer".to_owned());

    let width = 90;
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24))
        .expect("the test backend builds");
    terminal
        .draw(|frame| app.render(frame))
        .expect("the frame draws");
    let buffer = terminal.backend().buffer().clone();
    let rows: Vec<String> = (0..24)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect();

    let row = rows
        .iter()
        .find(|row| row.contains("[failed:"))
        .unwrap_or_else(|| panic!("no failed token drawn: {rows:#?}"));
    assert!(row.contains("[failed: connection reset by peer]"), "{row}");
    assert!(!row.contains("(o retries)"), "{row}");
}

/// `Esc` on a message whose download is in flight queues that download's cancel,
/// once; with nothing in flight under the cursor it queues nothing.
#[test]
fn esc_cancels_the_download_under_the_cursor_only_while_one_is_in_flight() {
    let mut app = App::mock();
    app.apply_latest(vec![
        message(1, "text"),
        with_media(2, "", domain::message::MediaKind::Photo),
        message(3, "text"),
    ]);
    app.handle_key(press(KeyCode::Char('k')));
    assert_eq!(reading(&app), Some(2));

    app.handle_key(press(KeyCode::Esc));
    assert_eq!(app.take_action(), None, "nothing is in flight to cancel");

    app.conversation.downloads.start(MOCK_CHAT, 2);
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.take_action(),
        Some(Action::CancelMediaDownload {
            chat_id: MOCK_CHAT,
            message_id: 2,
        })
    );
    assert_eq!(app.take_action(), None, "one cancel, not two");
}

/// `o` on a message without media queues nothing and says which key would
/// have opened something.
#[test]
fn o_on_a_message_without_media_refuses() {
    let mut app = App::mock();
    app.apply_latest(page(&[1, 2, 3]));
    app.handle_key(press(KeyCode::Char('k')));

    key(&mut app, 'o');

    assert_eq!(app.status_text(), crate::app::NOTHING_TO_OPEN);
    assert_eq!(app.take_action(), None, "nothing is queued");
    assert_eq!(reading(&app), Some(2), "and the reader stays put");
}

#[test]
fn attach_confirms_supported_media_then_queues_an_optimistic_upload() {
    let mut app = App::mock();

    run_command_line(&mut app, "attach /tmp/weekend.JPG");

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.status_text(), "attach image weekend.JPG? (y/n)");
    key(&mut app, 'y');

    let placeholder = app
        .conversation
        .conversation
        .window
        .iter()
        .last()
        .expect("upload placeholder is in the conversation");
    let temp_id = placeholder.id;
    assert!(temp_id < 0);
    assert_eq!(placeholder.text, "");
    assert_eq!(placeholder.media, Some(domain::message::MediaKind::Photo));
    assert_eq!(placeholder.status, MessageStatus::Sending);
    app.conversation.downloads.start(MOCK_CHAT, temp_id);
    app.conversation
        .downloads
        .progress(MOCK_CHAT, temp_id, 42, Some(100));
    assert_eq!(
        crate::rows::status_suffix(
            &app,
            app.conversation
                .conversation
                .message(temp_id)
                .expect("upload placeholder remains visible")
        )
        .as_deref(),
        Some("[image… 42%]  [sending…]")
    );
    assert_eq!(
        app.take_action(),
        Some(Action::SendAttachment {
            chat_id: MOCK_CHAT,
            temp_id,
            path: "/tmp/weekend.JPG".into(),
            kind: domain::message::MediaKind::Photo,
        })
    );
    assert_eq!(app.take_action(), None);
}

#[test]
fn attach_sends_one_confirmed_upload_for_caption_or_album() {
    use domain::message::MediaKind;
    for (command, names, expected_kind, expected_caption) in [
        (
            r#"attach my file.pdf --caption "read this""#,
            vec!["my file.pdf"],
            MediaKind::File,
            "read this",
        ),
        (
            r#"attach --album "my photo.png" b.jpg --caption "روز خوب""#,
            vec!["my photo.png", "b.jpg"],
            MediaKind::Photo,
            "روز خوب",
        ),
        (
            "attach --album a.pdf b.txt",
            vec!["a.pdf", "b.txt"],
            MediaKind::File,
            "",
        ),
    ] {
        let mut app = App::mock();
        run_command_line(&mut app, command);
        assert_eq!(app.take_action(), None);
        assert_eq!(app.ui.mode, Mode::Confirm);
        key(&mut app, 'y');
        let Some(Action::SendMediaGroup {
            chat_id,
            temp_id,
            paths,
            kind,
            caption,
        }) = app.take_action()
        else {
            panic!("missing upload for {command}");
        };
        assert_eq!(chat_id, MOCK_CHAT);
        assert_eq!(
            paths,
            names
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(caption, expected_caption);
        assert_eq!(kind, expected_kind);
        assert_eq!(
            app.conversation
                .conversation
                .message(temp_id)
                .expect("placeholder")
                .media,
            Some(kind)
        );
        assert_eq!(app.take_action(), None);
    }
}

#[test]
fn attach_rejects_malformed_captions_and_invalid_albums() {
    for args in [
        "a.jpg --caption",
        "a.jpg --caption unquoted",
        r#"a.jpg --caption "unfinished"#,
        "--album a.jpg",
        "--album a.jpg b.pdf",
        "--album a.jpg b.zip",
        "--album a.jpg b.jpg c.jpg d.jpg e.jpg f.jpg g.jpg h.jpg i.jpg j.jpg k.jpg",
    ] {
        let mut app = App::mock();
        run_command_line(&mut app, &format!("attach {args}"));
        assert_eq!(app.ui.mode, Mode::Normal, "{args}");
        assert_eq!(app.take_action(), None);
    }
}

#[test]
fn attach_limits_captions_by_character_count() {
    for size in [1024, 1025] {
        let mut app = App::mock();
        run_command_line(
            &mut app,
            &format!(r#"attach --draft.jpg --caption "{}""#, "日".repeat(size)),
        );
        assert_eq!(app.ui.mode == Mode::Confirm, size == 1024);
    }
}

#[test]
fn attach_voice_waits_for_a_busy_send_without_losing_the_note() {
    let mut app = App::mock();
    app.begin_send(-42);
    run_command_line(&mut app, "attach --voice");
    assert_eq!(app.recording_chat(), None);
    assert_eq!(app.status_text(), "a message is already on its way");
    assert_eq!(app.take_action(), None);
    app.end_send(-42);

    run_command_line(&mut app, "attach --voice");
    key(&mut app, 'y');
    app.take_recording_action();
    app.handle_key(press(KeyCode::Enter));
    app.take_recording_action();
    app.begin_send(-42);
    key(&mut app, 'y');
    assert_eq!(app.recording_chat(), Some(MOCK_CHAT));
    assert_eq!(app.take_action(), None);
    app.end_send(-42);
    key(&mut app, 'y');
    assert!(matches!(app.take_action(), Some(Action::SendVoice { .. })));
}

#[test]
fn attach_voice_needs_consent_then_stop_then_confirmation() {
    let mut app = App::mock();
    key(&mut app, ':');
    type_text(&mut app, "attach");
    assert_eq!(app.status_text(), crate::app::ATTACH_USAGE);
    type_text(&mut app, " --voice");
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(app.status_text(), "record voice note? (y/n)");
    assert_eq!(app.take_action(), None);
    key(&mut app, 'y');
    assert_eq!(
        app.take_recording_action(),
        Some(Action::StartRecording { chat_id: MOCK_CHAT })
    );
    assert_eq!(app.recording_chat(), Some(MOCK_CHAT));
    key(&mut app, 'y');
    assert_eq!(app.take_action(), None);
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(app.take_recording_action(), Some(Action::StopRecording));
    assert_eq!(app.status_text(), "send voice note? (y/n)");
    key(&mut app, 'y');
    assert_eq!(app.recording_chat(), None);
    let Some(Action::SendVoice {
        chat_id: MOCK_CHAT,
        temp_id,
    }) = app.take_recording_action()
    else {
        panic!("missing confirmed voice send");
    };
    assert_eq!(
        app.conversation
            .conversation
            .message(temp_id)
            .expect("voice placeholder")
            .media,
        Some(domain::message::MediaKind::Voice)
    );
    assert_eq!(app.take_action(), None);
}

#[test]
fn attach_voice_cancels_before_or_after_stop() {
    for stop in [false, true] {
        let mut app = App::mock();
        run_command_line(&mut app, "attach --voice");
        key(&mut app, 'y');
        app.take_recording_action();
        if stop {
            app.handle_key(press(KeyCode::Enter));
            app.take_recording_action();
        }
        app.handle_key(press(KeyCode::Esc));
        assert_eq!(app.take_recording_action(), Some(Action::CancelRecording));
        assert_eq!(app.recording_chat(), None);
        assert_eq!(app.ui.mode, Mode::Normal);
        assert_eq!(app.take_action(), None);
    }
}

#[test]
fn attach_refuses_unsupported_extensions_and_missing_paths() {
    let mut app = App::mock();
    run_command_line(&mut app, "attach");
    assert_eq!(app.status_text(), crate::app::ATTACH_USAGE);

    run_command_line(&mut app, "attach archive.zip");
    assert_eq!(
        app.status_text(),
        "Files: jpg, png, webp, pdf, docx, txt. Record with :attach --voice."
    );
    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.take_action(), None);
}

#[test]
fn opening_a_failed_upload_retries_the_same_placeholder() {
    let mut app = App::mock();
    let id = app
        .conversation
        .queue_media_send(domain::message::MediaKind::Photo, None);
    assert!(app.fail_send(id, "cancelled".to_owned()));

    key(&mut app, 'o');

    assert_eq!(
        app.take_action(),
        Some(Action::RetryUpload {
            chat_id: MOCK_CHAT,
            temp_id: id,
        })
    );
    assert_eq!(
        app.conversation
            .conversation
            .message(id)
            .map(|message| message.status),
        Some(MessageStatus::Sending)
    );
    assert_eq!(app.conversation.sending, Some(id));
}

#[test]
fn opening_an_upload_that_is_still_sending_refuses() {
    let mut app = App::mock();
    let id = app
        .conversation
        .queue_media_send(domain::message::MediaKind::Photo, None);
    app.begin_send(id);

    key(&mut app, 'o');

    assert_eq!(app.status_text(), crate::app::UPLOAD_NOT_READY);
    assert_eq!(app.take_action(), None);
}

#[test]
fn save_requires_a_destination_and_media_on_disk() {
    let mut app = App::mock();
    run_command_line(&mut app, "save");
    assert_eq!(app.status_text(), crate::app::SAVE_USAGE);

    app.apply_latest(vec![
        message(1, "text"),
        with_media(2, "", domain::message::MediaKind::Photo),
        message(3, "text"),
    ]);
    app.handle_key(press(KeyCode::Char('k')));
    run_command_line(&mut app, "save /tmp/copy.jpg");
    assert_eq!(
        app.take_action(),
        Some(Action::SaveMedia {
            chat_id: MOCK_CHAT,
            message_id: 2,
            path: "/tmp/copy.jpg".into(),
            typed: "/tmp/copy.jpg".to_owned(),
        })
    );
}

#[test]
fn saving_an_upload_uses_copy_for_its_status() {
    let mut app = App::mock();
    let sending = app
        .conversation
        .queue_media_send(domain::message::MediaKind::Photo, None);

    run_command_line(&mut app, "save /tmp/copy.jpg");
    assert_eq!(
        app.status_text(),
        "Nothing to save yet: the upload is still running."
    );
    assert_eq!(app.take_action(), None);

    assert!(app.fail_send(sending, "cancelled".to_owned()));
    run_command_line(&mut app, "save /tmp/copy.jpg");
    assert_eq!(app.ui.status, "Nothing to save: the file is not here.");
    assert_eq!(app.take_action(), None);
}

#[test]
fn esc_cancels_an_upload_and_dismiss_drops_failed_upload() {
    let mut app = App::mock();
    let id = app
        .conversation
        .queue_media_send(domain::message::MediaKind::File, None);
    app.begin_send(id);
    key(&mut app, 'k');
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(
        app.take_action(),
        Some(Action::CancelUpload { temp_id: id })
    );

    app.end_send(id);
    assert!(app.fail_send(id, "cancelled".to_owned()));
    key(&mut app, 'j');
    key(&mut app, 'D');
    assert_eq!(
        app.take_action(),
        Some(Action::DismissUpload { temp_id: id })
    );
    assert!(app.conversation.conversation.message(id).is_none());
}

#[test]
fn attachment_prompts_and_refusals_fit_status_row() {
    let mut app = App::mock();
    run_command_line(
        &mut app,
        "attach /tmp/a-very-long-name-that-is-still-short-enough.pdf",
    );

    let prompt = app.status_text();
    assert!(prompt.starts_with("attach file a-very-long-name"));
    assert!(crate::wrap::columns(&prompt) + STATUS_PREFIX_CELLS <= 80);

    for refusal in [
        crate::app::ATTACH_USAGE,
        crate::app::SAVE_USAGE,
        crate::app::NOTHING_TO_OPEN,
        crate::app::NOTHING_TO_SAVE,
        crate::app::UPLOAD_NOT_READY,
        crate::app::SAVE_UPLOAD_NOT_READY,
        crate::app::SAVE_FILE_NOT_HERE,
        crate::app::ATTACH_NEEDS_CONVERSATION,
    ] {
        assert!(
            crate::wrap::columns(refusal) + STATUS_PREFIX_CELLS <= 80,
            "{refusal:?} exceeds the status row"
        );
    }
    assert!(
        crate::wrap::columns(crate::app::ATTACH_KINDS) <= 80,
        "attachment kinds copy exceeds the status row"
    );
}

#[test]
fn ctrl_c_quits_from_the_normal_mode_and_the_quit_prompt() {
    let mut app = App::mock();
    app.handle_key(press_ctrl('c'));
    assert!(app.ui.should_quit);

    let mut app = App::mock();
    key(&mut app, 'q');
    assert_eq!(app.ui.mode, Mode::Confirm);
    app.handle_key(press_ctrl('c'));
    assert!(app.ui.should_quit, "Ctrl-C answers the prompt by quitting");
}

#[test]
fn a_plain_key_does_not_quit_on_the_global_path() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('j')));
    assert!(!app.ui.should_quit);
}

// ---- the global search: `?`, `:search`, and the status line ------------

/// A global hit in `chat_id` with `text`, as the net layer hands it over.
fn global_hit(chat_id: i64, message_id: i64) -> domain::global_search::GlobalHit {
    domain::global_search::GlobalHit {
        chat_id,
        message_id,
        text: format!("hit {message_id}"),
        media: None,
        sent_at: None,
        outgoing: false,
    }
}

/// `?` opens the global prompt from the conversation, where `/` opens the
/// window search.
#[test]
fn a_question_mark_in_the_conversation_opens_the_global_prompt() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('?')));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::GlobalSearch);
    assert_eq!(app.prompt_prefix(), "?", "it echoes the key that asked");
    assert!(
        !app.input.line.purpose().is_buffer(),
        "one line, insert only"
    );
    assert_eq!(app.input.line.text(), "", "nothing is pre-filled");
}

/// `?` opens the same prompt from the chat list, which has no window to search.
#[test]
fn a_question_mark_on_the_chat_list_opens_the_global_prompt() {
    let mut app = on_the_chat_list();
    app.handle_key(press(KeyCode::Char('?')));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::GlobalSearch);
}

/// The title names the prompt; the hint row is the line's own, as it is for
/// the other one-line queries.
#[test]
fn the_global_prompt_is_titled_search() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('?')));

    assert_eq!(widgets::input_bar::title(&app), " Search ");
}

/// Submitting queues exactly one global search, trimmed, and begins it.
#[test]
fn submitting_a_global_query_queues_exactly_one_search() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('?')));
    type_text(&mut app, "  hello  ");

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::GlobalSearch {
            spec: SearchSpec::plain("hello")
        }),
        "the query is trimmed on its way out"
    );
    assert_eq!(app.take_action(), None, "one action per submit");
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(
        app.global_search().spec().map(|s| s.echo.as_str()),
        Some("hello")
    );
    assert!(app.global_search().in_flight(), "the search has begun");
}

/// `:search <query>` runs the search at once, with nothing left to edit.
#[test]
fn colon_search_with_a_query_queues_exactly_one_search() {
    let mut app = App::mock();
    run_command_line(&mut app, "search  ada lovelace ");

    assert_eq!(
        app.take_action(),
        Some(Action::GlobalSearch {
            spec: SearchSpec::plain("ada lovelace")
        })
    );
    assert_eq!(app.take_action(), None);
    assert_eq!(
        app.global_search().spec().map(|s| s.echo.as_str()),
        Some("ada lovelace")
    );
}

/// `:search` with no query repeats the last global search, as `/` does.
#[test]
fn an_empty_colon_search_repeats_the_last_global_search() {
    let mut app = App::mock();
    run_command_line(&mut app, "search hello");
    let _ = app.take_action();

    run_command_line(&mut app, "search");

    assert_eq!(
        app.take_action(),
        Some(Action::GlobalSearch {
            spec: SearchSpec::plain("hello")
        }),
        "asked again, because the answer may have changed"
    );
    assert_eq!(
        app.global_search().spec().map(|s| s.echo.as_str()),
        Some("hello")
    );
}

/// With no earlier global search, a bare `:search` says so and asks nothing.
#[test]
fn a_bare_colon_search_with_nothing_to_repeat_asks_nothing() {
    let mut app = App::mock();
    run_command_line(&mut app, "search");

    assert_eq!(app.take_action(), None);
    assert_eq!(app.ui.status, "no previous global search");
    assert!(!app.global_search().is_active());
}

/// An empty `?` submit repeats the last global search, as an empty `/` does.
#[test]
fn an_empty_question_mark_submit_repeats_the_last_global_search() {
    let mut app = App::mock();
    run_command_line(&mut app, "search hello");
    let _ = app.take_action();

    app.handle_key(press(KeyCode::Char('?')));
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::GlobalSearch {
            spec: SearchSpec::plain("hello")
        })
    );
    assert_eq!(app.take_action(), None);
}

/// A refused query flashes the parser's sentence, reopens the prompt with the
/// line as typed, and queues nothing.
#[test]
fn a_refused_query_keeps_the_prompt_open_and_sends_nothing() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('?')));
    type_text(&mut app, "media:photo");

    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.take_action(), None, "nothing was asked of the server");
    assert_eq!(
        app.ui.status,
        "media:photo is not a media filter: try photo_video."
    );
    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::GlobalSearch);
    assert_eq!(app.input.line.text(), "media:photo", "the line is kept");
    assert!(!app.global_search().is_active());
    assert_eq!(
        app.status_text(),
        "media:photo is not a media filter: try photo_video.",
        "the refusal must outrank the vocabulary, or the reader never sees it"
    );
}

/// An empty submit after a filtered search reuses that spec, filters and all.
#[test]
fn a_repeat_reuses_the_stored_spec_with_its_filters() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('?')));
    type_text(&mut app, "media:voice since:2026-03-01 hello");
    app.handle_key(press(KeyCode::Enter));

    let Some(Action::GlobalSearch { spec: filtered }) = app.take_action() else {
        panic!("the filtered search is queued");
    };
    assert_eq!(filtered.media, domain::global_search::MediaFilter::Voice);
    assert!(filtered.since.is_some(), "the date is in the spec");
    assert_eq!(filtered.text, "hello");

    app.handle_key(press(KeyCode::Char('?')));
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::GlobalSearch { spec: filtered }),
        "the stored spec, not a reparse of an empty line"
    );
}

/// A query with no filter tokens carries exactly the words that were typed.
#[test]
fn an_unfiltered_query_still_carries_the_typed_words() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('?')));
    type_text(&mut app, "ada lovelace");
    app.handle_key(press(KeyCode::Enter));

    let Some(Action::GlobalSearch { spec }) = app.take_action() else {
        panic!("the search is queued");
    };
    assert_eq!(spec.text, "ada lovelace");
    assert_eq!(spec.echo, "ada lovelace");
    assert_eq!(spec.media, domain::global_search::MediaFilter::None);
    assert_eq!((spec.since, spec.until), (None, None));
}

/// The `/` on each pane keeps its meaning: the window search in the
/// conversation, the person search on the list. `?` changes neither.
#[test]
fn a_global_search_leaves_both_slash_prompts_alone() {
    let mut app = App::mock();
    run_command_line(&mut app, "search hello");
    let _ = app.take_action();

    app.handle_key(press(KeyCode::Char('/')));
    assert_eq!(app.input.line.purpose(), PromptKind::Search);
    app.handle_key(press(KeyCode::Esc));

    // The overlay owns the pane keys while it is up, so Esc closes it first.
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Char('/')));
    assert_eq!(app.input.line.purpose(), PromptKind::NewChat);
}

/// Nine hits across three chats, newest first, as the server sends them: four
/// in chat 1, three in chat 2, two in chat 3.
fn nine_in_three_chats() -> Vec<domain::global_search::GlobalHit> {
    vec![
        global_hit(1, 9),
        global_hit(1, 8),
        global_hit(1, 7),
        global_hit(1, 6),
        global_hit(2, 5),
        global_hit(2, 4),
        global_hit(2, 3),
        global_hit(3, 2),
        global_hit(3, 1),
    ]
}

/// The artifact's filter vocabulary is the only thing the status can say while
/// the global prompt is open; every other prompt keeps its hint.
#[test]
fn the_status_line_names_the_filter_vocabulary_while_the_prompt_is_open() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('?')));

    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.input.line.purpose(), PromptKind::GlobalSearch);
    assert_eq!(
        app.status_text(),
        "Filters: photo_video, document, music, voice, url — since:, until:"
    );
}

/// Every row in the artifact's status table, as the rendered status line.
#[test]
#[allow(clippy::too_many_lines)]
fn the_status_line_names_each_global_search_state() {
    let mut app = App::mock();

    run_command_line(&mut app, "search tickets");
    assert_eq!(app.status_text(), "?tickets — searching…");

    assert!(app.adopt_global_search(
        &SearchSpec::plain("tickets"),
        nine_in_three_chats(),
        9,
        0,
        false
    ));
    assert_eq!(app.status_text(), "?tickets — 9 results in 3 chats");

    run_command_line(&mut app, "search hi");
    assert!(app.adopt_global_search(
        &SearchSpec::plain("hi"),
        vec![global_hit(1, 1)],
        1,
        0,
        false
    ));
    assert_eq!(app.status_text(), "?hi — 1 result in 1 chat");

    run_command_line(&mut app, "search three");
    assert!(app.adopt_global_search(
        &SearchSpec::plain("three"),
        vec![global_hit(1, 1), global_hit(1, 2), global_hit(1, 3)],
        3,
        0,
        false
    ));
    assert_eq!(app.status_text(), "?three — 3 results in 1 chat");

    run_command_line(&mut app, "search zebra");
    assert!(app.adopt_global_search(&SearchSpec::plain("zebra"), Vec::new(), 0, 0, false));
    assert_eq!(app.status_text(), "?zebra — no matches");

    run_command_line(&mut app, "search tickets");
    assert!(app.adopt_global_search(
        &SearchSpec::plain("tickets"),
        nine_in_three_chats(),
        12,
        3,
        false
    ));
    assert_eq!(
        app.status_text(),
        "?tickets — 9 results in 3 chats, 3 dropped"
    );

    run_command_line(&mut app, "search zebra");
    assert!(app.adopt_global_search(&SearchSpec::plain("zebra"), Vec::new(), 0, 4, false));
    assert_eq!(app.status_text(), "?zebra — no matches, 4 dropped");

    let gate = SearchSpec::plain("gate");
    app.begin_global_search(&gate);
    assert!(app.adopt_global_search(
        &gate,
        vec![
            global_hit(1, 7),
            global_hit(1, 6),
            global_hit(1, 5),
            global_hit(1, 4),
            global_hit(2, 3),
            global_hit(2, 2),
            global_hit(2, 1),
        ],
        9,
        0,
        true
    ));
    app.begin_global_search(&gate);
    assert_eq!(
        app.status_text(),
        "?gate — 7 results in 2 chats, loading more…"
    );

    let tickets = SearchSpec::plain("tickets");
    app.begin_global_search(&tickets);
    assert!(app.adopt_global_search(&tickets, nine_in_three_chats(), 9, 0, false));
    assert!(app.pause_global_search(&tickets, Duration::from_secs(42)));
    assert_eq!(
        app.status_text(),
        "?tickets — 9 results in 3 chats, paused: retry in 42s"
    );

    app.conversation.global_search.clear();
    app.begin_global_search(&tickets);
    assert!(app.pause_global_search(&tickets, Duration::from_secs(42)));
    assert_eq!(app.status_text(), "?tickets — paused: retry in 42s");

    let photo = SearchSpec {
        media: domain::global_search::MediaFilter::PhotoVideo,
        ..SearchSpec::plain("tickets")
    };
    app.begin_global_search(&photo);
    assert!(app.adopt_global_search(&photo, nine_in_three_chats(), 9, 0, false));
    assert_eq!(app.status_text(), "?tickets — photo_video — 9 results");

    let both_dates = SearchSpec {
        media: domain::global_search::MediaFilter::PhotoVideo,
        since: Some(1_767_225_600), // 2026-01-01
        until: Some(1_769_904_000), // 2026-02-01
        ..SearchSpec::plain("tickets")
    };
    app.begin_global_search(&both_dates);
    assert!(app.adopt_global_search(&both_dates, nine_in_three_chats(), 9, 0, false));
    assert_eq!(
        app.status_text(),
        "?tickets — photo_video, 2026-01-01 to 2026-02-01 — 9 results"
    );

    let since_only = SearchSpec {
        since: Some(1_767_225_600),
        ..SearchSpec::plain("tickets")
    };
    app.begin_global_search(&since_only);
    assert!(app.adopt_global_search(&since_only, nine_in_three_chats(), 9, 0, false));
    assert_eq!(app.status_text(), "?tickets — from 2026-01-01 — 9 results");

    let until_only = SearchSpec {
        until: Some(1_769_904_000),
        ..SearchSpec::plain("tickets")
    };
    app.begin_global_search(&until_only);
    assert!(app.adopt_global_search(&until_only, nine_in_three_chats(), 9, 0, false));
    assert_eq!(app.status_text(), "?tickets — to 2026-02-01 — 9 results");

    app.begin_global_search(&tickets);
    assert!(app.fail_global_search(&tickets, "offline".to_owned()));
    assert_eq!(app.status_text(), "?tickets — search failed (offline)");
}

/// An over-long query loses its own tail, never the count behind it.
#[test]
fn a_long_query_yields_before_the_count() {
    let mut app = App::mock();
    answer_global(&mut app, &"x".repeat(90), nine_in_three_chats());

    let status = app.status_text();
    assert!(
        status.contains("… — 9 results in 3 chats"),
        "the echo is cut and the count kept: {status:?}"
    );
    assert!(
        crate::wrap::columns(&status) <= LABEL_CELLS,
        "{status:?} is {} cells, over the {LABEL_CELLS} budget",
        crate::wrap::columns(&status)
    );
}

/// The cells the mode label, its space and the connection dot take before the
/// status sentence: ` NORMAL ` and a space, then `● `.
const STATUS_PREFIX_CELLS: usize = 11;

/// A query that itself holds `" — "` is cut in the echo, not at its own dash, so
/// the count behind it survives.
#[test]
fn a_query_with_a_dash_yields_before_the_count() {
    let mut app = App::mock();
    let query = format!("{} — {}", "a".repeat(40), "b".repeat(40));
    answer_global(&mut app, &query, nine_in_three_chats());

    let status = app.status_text();

    assert!(
        status.ends_with("… — 9 results in 3 chats"),
        "the echo is cut and the count kept: {status:?}"
    );
    assert!(crate::wrap::columns(&status) + STATUS_PREFIX_CELLS <= 80);
}

/// Filters, count, drops and a pause together outrun the bar: the pause goes,
/// and the filter and the count stay.
#[test]
fn a_filtered_paused_label_keeps_the_filter_and_the_count() {
    let mut app = App::mock();
    let spec = SearchSpec {
        media: domain::global_search::MediaFilter::PhotoVideo,
        since: Some(1_767_225_600),
        until: Some(1_769_904_000),
        ..SearchSpec::plain("tickets")
    };
    app.begin_global_search(&spec);
    assert!(app.adopt_global_search(&spec, nine_in_three_chats(), 9, 12, false));
    assert!(app.pause_global_search(&spec, Duration::from_secs(42)));

    let status = app.status_text();

    assert!(
        status.contains("photo_video, 2026-01-01 to 2026-02-01 — 9 results"),
        "{status:?}"
    );
    assert!(
        !status.contains("paused"),
        "the pause yields first: {status:?}"
    );
    assert!(
        crate::wrap::columns(&status) + STATUS_PREFIX_CELLS <= 80,
        "{status:?}"
    );
}

/// A persistent status (`:nope`) is not about the typed words, so the prompt
/// still names the filters.
#[test]
fn a_persistent_status_does_not_hide_the_filter_vocabulary() {
    let mut app = App::mock();
    run_command_line(&mut app, "nope");
    assert_eq!(app.status_text(), "unknown command: :nope");

    app.handle_key(press(KeyCode::Char('?')));

    assert_eq!(
        app.status_text(),
        "Filters: photo_video, document, music, voice, url — since:, until:"
    );
}

/// The line the artifact draws, mode label included, never runs past 80 cells.
#[test]
fn no_status_row_exceeds_eighty_cells() {
    let mut app = App::mock();
    answer_global(&mut app, &"x".repeat(90), nine_in_three_chats());
    assert!(crate::wrap::columns(&app.status_text()) + STATUS_PREFIX_CELLS <= 80);

    let rows = frame_rows(&app);
    for (y, row) in rows.iter().enumerate() {
        assert!(
            crate::wrap::columns(row) <= 80,
            "row {y} is {} cells: {row:?}",
            crate::wrap::columns(row)
        );
    }

    app.handle_key(press(KeyCode::Char('?')));
    assert_eq!(
        app.status_text(),
        "Filters: photo_video, document, music, voice, url — since:, until:"
    );
    let rows = frame_rows(&app);
    for (y, row) in rows.iter().enumerate() {
        assert!(
            crate::wrap::columns(row) <= 80,
            "prompt row {y} is {} cells: {row:?}",
            crate::wrap::columns(row)
        );
    }
}

/// A flood wait is a pause now: the old failure row is gone.
#[test]
fn a_flood_wait_no_longer_reads_as_a_search_failure() {
    let mut app = App::mock();
    let spec = SearchSpec::plain("tickets");
    app.begin_global_search(&spec);
    assert!(app.pause_global_search(&spec, Duration::from_secs(42)));

    assert_eq!(app.status_text(), "?tickets — paused: retry in 42s");
    assert!(
        !app.status_text().contains("search failed"),
        "a wait is not a failure"
    );
}

/// An answer to a query the reader has since replaced is refused, and the
/// status line keeps naming the newer query.
#[test]
fn a_replaced_global_answer_does_not_reach_the_status_line() {
    let mut app = App::mock();
    run_command_line(&mut app, "search first");
    run_command_line(&mut app, "search second");

    assert!(!app.adopt_global_search(
        &SearchSpec::plain("first"),
        vec![global_hit(1, 1)],
        1,
        1,
        false
    ));
    assert_eq!(app.status_text(), "?second — searching…");
    assert_eq!(app.global_dropped(), 0);
}

/// The person search outranks the global one: it is the question the reader
/// asked most recently from the list, and its label names where it stands.
#[test]
fn the_user_search_label_outranks_the_global_search_label() {
    let mut app = App::mock();
    start_user_search(&mut app, "ada");
    run_command_line(&mut app, "search hello");

    assert_eq!(app.status_text(), "/ada — searching…");
}

// ---- the global search overlay: render, walk, accept, dismiss ----------

/// A global hit in `chat_id` whose text is `text`, sent at a fixed moment.
fn global_text(chat_id: i64, message_id: i64, text: &str) -> domain::global_search::GlobalHit {
    domain::global_search::GlobalHit {
        chat_id,
        message_id,
        text: text.to_owned(),
        media: None,
        sent_at: Some(1_730_000_000),
        outgoing: false,
    }
}

/// Starts a global search for `query` and answers it with `hits`.
fn answer_global(app: &mut App, query: &str, hits: Vec<domain::global_search::GlobalHit>) {
    let spec = SearchSpec::plain(query);
    app.begin_global_search(&spec);
    let total = hits.len();
    assert!(app.adopt_global_search(&spec, hits, total, 0, false));
}

/// Starts a global search for `query` and answers it with the first of several
/// pages: `total` matches exist, and the server named a cursor for the rest.
fn answer_global_with_more(
    app: &mut App,
    query: &str,
    hits: Vec<domain::global_search::GlobalHit>,
) {
    let spec = SearchSpec::plain(query);
    let total = hits.len() + 1;
    app.begin_global_search(&spec);
    assert!(app.adopt_global_search(&spec, hits, total, 0, true));
}

/// The 80x24 frame's buffer, for reading styles as well as text.
fn frame_buffer(app: &App) -> ratatui::buffer::Buffer {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
        .expect("the test backend builds");
    terminal
        .draw(|frame| app.render(frame))
        .expect("the frame draws");
    terminal.backend().buffer().clone()
}

/// The 80x24 frame as one string per row.
fn frame_rows(app: &App) -> Vec<String> {
    let buffer = frame_buffer(app);
    (0..24)
        .map(|y| {
            (0..80)
                .map(|x| buffer[(x as u16, y as u16)].symbol())
                .collect()
        })
        .collect()
}

/// The cell column where `needle` starts on the frame's row `y`.
fn column_of(rows: &[String], y: usize, needle: &str) -> usize {
    let row: Vec<char> = rows[y].chars().collect();
    let needle: Vec<char> = needle.chars().collect();
    row.windows(needle.len())
        .position(|window| window == needle.as_slice())
        .expect("the text is on the row")
}

/// Whether the frame's cell is drawn in reverse video.
fn reversed_at(buffer: &ratatui::buffer::Buffer, x: usize, y: usize) -> bool {
    buffer[(x as u16, y as u16)]
        .modifier
        .contains(ratatui::style::Modifier::REVERSED)
}

/// The row of the frame that holds `needle`, if any.
fn row_of(rows: &[String], needle: &str) -> Option<usize> {
    rows.iter().position(|row| row.contains(needle))
}

/// Two chats' worth of hits, newest first as the domain keeps them: two in Ada
/// (chat 1) and one in Grace (chat 2), whose hit is the oldest of the three.
fn two_chat_hits() -> Vec<domain::global_search::GlobalHit> {
    vec![
        global_text(MOCK_CHAT, 902, "hit one"),
        global_text(MOCK_CHAT, 901, "hit two"),
        global_text(2, 900, "hit three"),
    ]
}

#[test]
fn the_overlay_groups_hits_under_a_header_with_each_chats_count() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", two_chat_hits());

    let rows = frame_rows(&app);
    assert!(
        row_of(&rows, "──── Ada Lovelace · 2 ").is_some(),
        "{rows:#?}"
    );
    assert!(
        row_of(&rows, "──── Grace Hopper · 1 ").is_some(),
        "{rows:#?}"
    );
}

#[test]
fn the_cursor_row_is_reverse_video_across_the_interior_and_nothing_else_is() {
    use ratatui::style::Modifier;

    let mut app = App::mock();
    let long = format!("hit one {}", "x".repeat(70));
    answer_global(
        &mut app,
        "hit",
        vec![
            global_text(MOCK_CHAT, 902, &long),
            global_text(MOCK_CHAT, 901, "hit two"),
        ],
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
        .expect("the test backend builds");
    terminal.draw(|frame| app.render(frame)).expect("draws");
    let buffer = terminal.backend().buffer().clone();
    let rows = frame_rows(&app);
    let cursor = row_of(&rows, "hit one").expect("the first hit is drawn");
    let second = cursor + 1;
    let other = row_of(&rows, "hit two").expect("the second hit is drawn");
    assert_eq!(other, second + 1, "the cursor's hit draws a second row");

    for y in [cursor, second] {
        for x in 1..79 {
            assert!(
                buffer[(x, y as u16)].modifier.contains(Modifier::REVERSED),
                "cell {x} of the cursor hit's row {y}"
            );
        }
    }
    for x in 1..79 {
        assert!(
            !buffer[(x, other as u16)]
                .modifier
                .contains(Modifier::REVERSED),
            "cell {x} of a row the cursor is not on"
        );
    }
}

#[test]
fn a_long_snippet_is_cut_around_its_match_with_ellipses() {
    let mut app = App::mock();
    let text = format!("{}needle{}", "a".repeat(120), "b".repeat(120));
    answer_global(&mut app, "needle", vec![global_text(MOCK_CHAT, 900, &text)]);

    let rows = frame_rows(&app);
    let first = row_of(&rows, "needle").expect("the match is on the first line");
    let second = first + 1;
    assert_eq!(
        rows[first].matches('…').count(),
        1,
        "the first line starts cut: {:?}",
        rows[first]
    );
    assert!(
        rows[second].contains('…'),
        "the second line ends cut: {:?}",
        rows[second]
    );
    let indent: String = rows[second].chars().skip(1).take(16).collect();
    assert_eq!(
        indent,
        " ".repeat(16),
        "the second line starts at the body column"
    );
}

/// A body of one line's cells or less is one row: no trailing blank line.
#[test]
fn a_short_body_draws_one_row() {
    let mut app = App::mock();
    let short = format!("needle{}", "x".repeat(54));
    answer_global(
        &mut app,
        "needle",
        vec![
            global_text(MOCK_CHAT, 902, &short),
            global_text(MOCK_CHAT, 901, "second hit"),
        ],
    );

    let rows = frame_rows(&app);
    let first = row_of(&rows, "needle").expect("the hit is drawn");
    assert!(
        !rows[first].contains('…'),
        "a body that fits is not cut: {:?}",
        rows[first]
    );
    assert_eq!(
        row_of(&rows, "second hit"),
        Some(first + 1),
        "the short body takes no second row: {rows:#?}"
    );
}

/// A body past the window is two rows, and only the cut end carries `…`.
#[test]
fn a_body_that_overflows_draws_two_rows() {
    let mut app = App::mock();
    let long = format!("needle{}", "x".repeat(144));
    answer_global(&mut app, "needle", vec![global_text(MOCK_CHAT, 902, &long)]);

    let rows = frame_rows(&app);
    let first = row_of(&rows, "needle").expect("the hit is drawn");
    let second = first + 1;
    assert_eq!(
        rows[first].matches('…').count() + rows[second].matches('…').count(),
        1,
        "the match is at the start, so only the tail is cut: {:?} {:?}",
        rows[first],
        rows[second]
    );
    let indent: String = rows[second].chars().skip(1).take(16).collect();
    assert_eq!(
        indent,
        " ".repeat(16),
        "the second row belongs to the hit: {:?}",
        rows[second]
    );
}

/// The second line starts at the body column the first line's body starts at.
#[test]
fn a_two_line_body_indents_its_second_line_to_the_snippet_column() {
    let mut app = App::mock();
    let long = format!("needle{}", "x".repeat(144));
    answer_global(&mut app, "needle", vec![global_text(MOCK_CHAT, 902, &long)]);

    let rows = frame_rows(&app);
    let first = row_of(&rows, "needle").expect("the hit is drawn");
    let second = first + 1;
    assert_eq!(column_of(&rows, first, "needle"), 17, "the body column");
    assert_eq!(
        rows[second].chars().nth(17),
        Some('x'),
        "the second line's body starts at the same column: {:?}",
        rows[second]
    );
}

/// The time and the sender tag are the first line's: the second carries the
/// gutter alone.
#[test]
fn time_and_tag_appear_only_on_the_first_line() {
    let mut app = App::mock();
    let long = format!("needle{}", "x".repeat(144));
    answer_global(&mut app, "needle", vec![global_text(MOCK_CHAT, 902, &long)]);

    let time = crate::date::clock(1_730_000_000, app.offset()).expect("the hit has a time");
    let rows = frame_rows(&app);
    let first = row_of(&rows, "needle").expect("the hit is drawn");
    let second = first + 1;

    assert!(rows[first].contains(&time), "the clock: {:?}", rows[first]);
    assert!(rows[first].contains("[them]"), "{:?}", rows[first]);
    assert!(
        !rows[second].contains(&time),
        "no clock: {:?}",
        rows[second]
    );
    assert!(
        !rows[second].contains("[them]"),
        "no tag: {:?}",
        rows[second]
    );
}

/// Both lines ink their matches, and the run between them stays plain.
#[test]
fn every_match_on_both_lines_is_inked() {
    let mut app = App::mock();
    let text = format!("needle{}needle{}", "a".repeat(60), "b".repeat(60));
    answer_global(&mut app, "needle", vec![global_text(MOCK_CHAT, 902, &text)]);

    let buffer = frame_buffer(&app);
    let rows = frame_rows(&app);
    let first = row_of(&rows, "needle").expect("the first match is drawn");
    let second = first + 1;
    assert!(
        rows[second].contains("needle"),
        "the second line carries a match too: {:?}",
        rows[second]
    );

    let match_fg = app.ui.theme.match_hit.fg.expect("a match is a foreground");
    for y in [first, second] {
        let at = column_of(&rows, y, "needle");
        for x in at..at + "needle".len() {
            assert_eq!(
                buffer[(x as u16, y as u16)].fg,
                match_fg,
                "row {y} cell {x} is a match: {:?}",
                rows[y]
            );
        }
    }

    let after_first = column_of(&rows, first, "needle") + "needle".len();
    assert_eq!(buffer[(after_first as u16, first as u16)].symbol(), "a");
    assert_ne!(
        buffer[(after_first as u16, first as u16)].fg,
        match_fg,
        "the run between the matches is not inked: {:?}",
        rows[first]
    );
    let before_second = column_of(&rows, second, "needle") - 1;
    assert_eq!(buffer[(before_second as u16, second as u16)].symbol(), "a");
    assert_ne!(
        buffer[(before_second as u16, second as u16)].fg,
        match_fg,
        "the run between the matches is not inked: {:?}",
        rows[second]
    );
}

/// The cursor reverses every row of the selected hit and no row of another.
#[test]
fn the_cursor_reverses_both_rows_of_a_hit_and_neither_row_of_a_neighbour() {
    let mut app = App::mock();
    let long = format!("longrow {}", "x".repeat(70));
    answer_global(
        &mut app,
        "hit",
        vec![
            global_text(MOCK_CHAT, 902, &long),
            global_text(MOCK_CHAT, 901, "neighbour hit"),
        ],
    );

    let buffer = frame_buffer(&app);
    let rows = frame_rows(&app);
    let first = row_of(&rows, "longrow").expect("the selected hit is drawn");
    let second = first + 1;
    let neighbour = row_of(&rows, "neighbour hit").expect("the neighbour is drawn");
    assert_eq!(
        neighbour,
        second + 1,
        "the selected hit draws two rows: {rows:#?}"
    );

    for y in [first, second] {
        for x in 1..79 {
            assert!(reversed_at(&buffer, x, y), "cell {x} of the hit's row {y}");
        }
    }
    for x in 1..79 {
        assert!(
            !reversed_at(&buffer, x, neighbour),
            "cell {x} of a row the cursor is not on"
        );
    }
}

/// One `j` walks past both rows of a hit, and `k` wraps over them.
#[test]
fn j_moves_by_hits_not_rows() {
    let mut app = App::mock();
    let long = format!("longrow {}", "x".repeat(70));
    answer_global(
        &mut app,
        "hit",
        vec![
            global_text(MOCK_CHAT, 902, &long),
            global_text(MOCK_CHAT, 901, "second hit"),
        ],
    );

    key_press(&mut app, KeyCode::Char('j'));
    assert_eq!(
        app.global_search().selected(),
        1,
        "one j, past the first hit's two rows"
    );

    let buffer = frame_buffer(&app);
    let rows = frame_rows(&app);
    let first = row_of(&rows, "longrow").expect("the first hit is drawn");
    let second = row_of(&rows, "second hit").expect("the second hit is drawn");
    for y in [first, first + 1] {
        assert!(
            !reversed_at(&buffer, 1, y),
            "the first hit's row {y} is not the cursor's"
        );
    }
    for x in 1..79 {
        assert!(
            reversed_at(&buffer, x, second),
            "cell {x} of the second hit"
        );
    }

    key_press(&mut app, KeyCode::Char('k'));
    assert_eq!(app.global_search().selected(), 0, "one k back");
    key_press(&mut app, KeyCode::Char('k'));
    assert_eq!(
        app.global_search().selected(),
        1,
        "k wraps to the last hit, not to its first row"
    );
}

/// Scrolling leaves the selected hit's last row on the last interior row.
#[test]
fn scrolling_keeps_the_selected_hits_last_row_visible() {
    let mut app = App::mock();
    let hits = (0..20)
        .map(|id| {
            global_text(
                MOCK_CHAT,
                9_000 + id,
                &format!("hit{id} {}", "x".repeat(70)),
            )
        })
        .collect();
    answer_global(&mut app, "hit", hits);

    key_press(&mut app, KeyCode::Char('G'));

    let rows = frame_rows(&app);
    assert_eq!(
        row_of(&rows, "hit19"),
        Some(20),
        "the last hit's first row, one above the last interior row: {rows:#?}"
    );
    let indent: String = rows[21].chars().skip(1).take(16).collect();
    assert_eq!(
        indent,
        " ".repeat(16),
        "its second row is on the last interior row: {rows:#?}"
    );
    assert!(
        rows[21].contains('x'),
        "the second row is drawn: {:?}",
        rows[21]
    );
    assert!(
        rows[22].contains("Esc: close"),
        "row 22 is the foot, so row 21 is the last interior one: {:?}",
        rows[22]
    );
}

/// An attachment with no caption is its label, and one row.
#[test]
fn a_media_only_hit_is_one_row() {
    let mut app = App::mock();
    let mut photo = global_text(MOCK_CHAT, 902, "");
    photo.media = Some(domain::message::MediaKind::Photo);
    answer_global(
        &mut app,
        "photo",
        vec![photo, global_text(MOCK_CHAT, 901, "second hit")],
    );

    let rows = frame_rows(&app);
    let first = row_of(&rows, "[image]").expect("the label is drawn");
    assert!(
        !rows[first].contains('…'),
        "the label is not cut: {:?}",
        rows[first]
    );
    assert_eq!(
        row_of(&rows, "second hit"),
        Some(first + 1),
        "the label takes one row: {rows:#?}"
    );
}

/// A wide-character body is split on character boundaries, not bytes or cells.
#[test]
fn a_multibyte_cut_lands_on_a_character_boundary() {
    let mut app = App::mock();
    let text = format!("needle{}", "字".repeat(100));
    answer_global(&mut app, "needle", vec![global_text(MOCK_CHAT, 902, &text)]);

    let rows = frame_rows(&app);
    let first = row_of(&rows, "needle").expect("the hit is drawn");
    let second = first + 1;

    assert_eq!(
        rows[first].matches('字').count(),
        28,
        "62 cells is 6 plus 28 two-cell glyphs: {:?}",
        rows[first]
    );
    assert_eq!(
        rows[second].matches('字').count(),
        30,
        "the second line is whole glyphs too: {:?}",
        rows[second]
    );
    assert!(
        rows[second].contains('…'),
        "the cut is marked: {:?}",
        rows[second]
    );
    assert!(
        !rows[first].contains('\u{fffd}') && !rows[second].contains('\u{fffd}'),
        "no glyph is broken across the cut: {:?} {:?}",
        rows[first],
        rows[second]
    );
}

#[test]
fn the_foot_names_the_keys_while_the_list_is_up_and_only_esc_otherwise() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", two_chat_hits());
    let rows = frame_rows(&app);
    let foot = row_of(&rows, "j/k: move").expect("the full hint is on the foot");
    assert!(rows[foot].contains("Esc: close"), "{:?}", rows[foot]);

    let mut app = App::mock();
    app.begin_global_search(&SearchSpec::plain("tickets"));
    let rows = frame_rows(&app);
    assert!(row_of(&rows, "j/k: move").is_none(), "{rows:#?}");
    assert!(row_of(&rows, "Esc: close").is_some(), "{rows:#?}");
    assert!(row_of(&rows, "searching…").is_some(), "{rows:#?}");
}

#[test]
fn the_empty_states_leave_the_body_blank_and_name_the_state_on_the_status_line() {
    let mut app = App::mock();
    app.begin_global_search(&SearchSpec::plain("tickets"));
    let rows = frame_rows(&app);
    assert!(row_of(&rows, "?tickets — searching…").is_some());
    assert!(
        row_of(&rows, "Ada Lovelace ·").is_none(),
        "no header while searching"
    );

    let mut app = App::mock();
    answer_global(&mut app, "zebra", Vec::new());
    let rows = frame_rows(&app);
    assert!(row_of(&rows, "?zebra — no matches").is_some(), "{rows:#?}");
    assert!(row_of(&rows, "Esc: close").is_some(), "{rows:#?}");

    let mut app = App::mock();
    app.begin_global_search(&SearchSpec::plain("tickets"));
    assert!(app.fail_global_search(&SearchSpec::plain("tickets"), "timeout".to_owned()));
    let rows = frame_rows(&app);
    assert!(
        row_of(&rows, "search failed (timeout)").is_some(),
        "{rows:#?}"
    );
    assert!(row_of(&rows, "Esc: close").is_some(), "{rows:#?}");
}

/// The chat and message ids the cursor is on.
fn cursor_hit(app: &App) -> Option<(i64, i64)> {
    app.global_search()
        .selected_hit()
        .map(|hit| (hit.chat_id, hit.message_id))
}

#[test]
fn j_and_k_skip_the_chat_headers_and_wrap_at_both_ends() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", two_chat_hits());

    key_press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.global_search().selected(), 1);
    key_press(&mut app, KeyCode::Char('j'));
    assert_eq!(
        app.global_search().selected(),
        2,
        "the Grace hit, past her header"
    );
    key_press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.global_search().selected(), 0, "j wraps to the top");
    key_press(&mut app, KeyCode::Char('k'));
    assert_eq!(app.global_search().selected(), 2, "k wraps to the bottom");
}

/// A key press with no modifiers, for the overlay's walk keys.
fn key_press(app: &mut App, code: KeyCode) {
    app.handle_key(press(code));
}

/// Reaching the last hit of a page asks for the one after it, exactly once.
#[test]
fn reaching_the_last_hit_asks_for_the_next_page() {
    let mut app = App::mock();
    answer_global_with_more(&mut app, "hit", two_chat_hits());
    assert_eq!(app.take_action(), None, "nothing is asked for on arrival");

    key_press(&mut app, KeyCode::Char('j'));
    key_press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.global_search().selected(), 2, "the page's last hit");

    assert_eq!(
        app.take_action(),
        Some(Action::MoreGlobal {
            spec: SearchSpec::plain("hit")
        }),
        "the end of the page asks for the next one"
    );
    assert_eq!(app.take_action(), None, "one request per page");
    assert!(
        app.global_search().is_paging(),
        "the rows stay while the next page is on its way"
    );
}

/// The rows and the full foot stay drawn while the next page is on its way.
#[test]
fn the_overlay_keeps_its_rows_and_foot_while_the_next_page_is_out() {
    let mut app = App::mock();
    answer_global_with_more(&mut app, "hit", two_chat_hits());
    key_press(&mut app, KeyCode::Char('j'));
    key_press(&mut app, KeyCode::Char('j'));
    assert!(app.global_search().is_paging());

    let rows = frame_rows(&app);

    assert!(row_of(&rows, "hit one").is_some(), "{rows:#?}");
    assert!(row_of(&rows, "hit three").is_some(), "{rows:#?}");
    assert!(
        row_of(
            &rows,
            "j/k: move  ⏎: open  { }: chat  gg/G: ends  Esc: close"
        )
        .is_some(),
        "the foot is unchanged: {rows:#?}"
    );
}

/// A second arrival at the end while a page is in flight asks for nothing: the
/// cursor is a round trip, not one per key.
#[test]
fn reaching_the_last_hit_while_in_flight_asks_once() {
    let mut app = App::mock();
    answer_global_with_more(&mut app, "hit", two_chat_hits());
    key_press(&mut app, KeyCode::Char('j'));
    key_press(&mut app, KeyCode::Char('j'));
    assert!(app.take_action().is_some(), "the first arrival asks");

    // Back to the top and down to the end again, all while the page is coming.
    key_press(&mut app, KeyCode::Char('j'));
    key_press(&mut app, KeyCode::Char('j'));
    key_press(&mut app, KeyCode::Char('j'));

    assert_eq!(app.global_search().selected(), 2);
    assert_eq!(app.take_action(), None, "one page is already on its way");
}

#[test]
fn braces_jump_between_chat_headers() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", two_chat_hits());
    key_press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.global_search().selected(), 1, "inside Ada's chat");

    key_press(&mut app, KeyCode::Char('{'));
    assert_eq!(app.global_search().selected(), 0, "back to Ada's header");
    key_press(&mut app, KeyCode::Char('}'));
    assert_eq!(app.global_search().selected(), 2, "on to Grace's header");
    key_press(&mut app, KeyCode::Char('}'));
    assert_eq!(app.global_search().selected(), 2, "no chat after Grace");
    key_press(&mut app, KeyCode::Char('{'));
    assert_eq!(app.global_search().selected(), 0, "back over Ada's header");
}

#[test]
fn gg_and_capital_g_go_to_the_first_and_last_hit() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", two_chat_hits());

    key_press(&mut app, KeyCode::Char('G'));
    assert_eq!(app.global_search().selected(), 2);
    key(&mut app, 'g');
    assert_eq!(
        app.global_search().selected(),
        2,
        "one g waits for its pair"
    );
    key(&mut app, 'g');
    assert_eq!(app.global_search().selected(), 0);
}

#[test]
fn enter_on_a_loaded_message_opens_its_chat_with_the_cursor_on_it() {
    let mut app = App::mock();
    let loaded = app
        .conversation
        .conversation
        .window
        .get(3)
        .expect("the sample conversation holds a fourth message")
        .id;
    answer_global(&mut app, "hit", vec![global_text(MOCK_CHAT, loaded, "hit")]);

    key_press(&mut app, KeyCode::Enter);

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(
        app.conversation.vim.cursor(),
        3,
        "the cursor moved to the message"
    );
    assert!(!app.global_search().is_active(), "the overlay is closed");
    assert_eq!(app.pending_jump(), None, "nothing was fetched");
}

#[test]
fn enter_on_an_unloaded_message_fetches_around_it_with_the_jumping_label() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", vec![global_text(2, 9_000, "hit in Grace")]);

    key_press(&mut app, KeyCode::Enter);

    assert_eq!(
        app.conversation.conversation.window.chat_id, 2,
        "Grace's chat is open"
    );
    let jump = app.pending_jump().expect("the message is not loaded");
    assert_eq!(jump.target_id, 9_000);
    assert_eq!(jump.kind, JumpKind::Search);
    let rows = frame_rows(&app);
    assert!(row_of(&rows, "Jumping…").is_some(), "{rows:#?}");
}

#[test]
fn esc_cancels_a_jump_in_flight() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", vec![global_text(2, 9_000, "hit in Grace")]);
    key_press(&mut app, KeyCode::Enter);
    assert!(app.pending_jump().is_some());

    key_press(&mut app, KeyCode::Esc);

    assert_eq!(app.pending_jump(), None);
}

#[test]
fn esc_closes_the_overlay_clears_the_query_and_returns_to_the_chat_list() {
    let mut app = App::mock();
    on_the_chat_list_then_search(&mut app);
    answer_global(
        &mut app,
        "tickets",
        vec![global_text(MOCK_CHAT, 900, "tickets")],
    );
    assert_eq!(
        app.ui.focus,
        Focus::Conversation,
        "the prompt returns focus to the pane"
    );

    key_press(&mut app, KeyCode::Esc);

    assert!(!app.global_search().is_active(), "the query is discarded");
    assert_eq!(app.global_search().spec().map(|s| s.echo.as_str()), None);
    assert_eq!(
        app.ui.focus,
        Focus::ChatList,
        "back on the pane it was raised from"
    );
    let rows = frame_rows(&app);
    assert!(
        row_of(&rows, "?tickets").is_none(),
        "the status label is gone: {rows:#?}"
    );
}

/// The chat list with `?` submitted, so the overlay is up and focus has moved on.
fn on_the_chat_list_then_search(app: &mut App) {
    app.handle_key(press(KeyCode::Char('h')));
    app.handle_key(press(KeyCode::Char('?')));
    type_text(app, "tickets");
    app.handle_key(press(KeyCode::Enter));
    app.take_action();
}

#[test]
fn question_mark_is_refused_while_the_new_chat_overlay_is_open() {
    let mut app = App::mock();
    start_user_search(&mut app, "x");
    assert!(app.user_search().is_active(), "the person overlay is up");

    app.handle_key(press(KeyCode::Char('?')));

    assert_ne!(app.input.line.purpose(), PromptKind::GlobalSearch);
    assert_ne!(app.ui.focus, Focus::Input, "no prompt opened over it");
}

#[test]
fn the_cursor_hit_is_read_back_through_the_walk_keys() {
    let mut app = App::mock();
    answer_global(&mut app, "hit", two_chat_hits());
    key_press(&mut app, KeyCode::Char('j'));
    assert_eq!(cursor_hit(&app), Some((MOCK_CHAT, 901)));
}

// ---- the top people on an empty new-chat query ------------------------

/// The status line while the empty lookup is out, and once it answers.
#[test]
fn the_empty_lookup_is_labelled_searching_then_by_its_count() {
    let mut app = App::mock();
    start_user_search(&mut app, "");
    assert_eq!(app.status_text(), "/ — searching…");
    assert!(
        !frame_rows(&app).iter().any(|row| row.contains("user-")),
        "in flight with nothing to show draws no overlay"
    );

    assert!(app.apply_users("", vec![candidate(7), candidate(3), candidate(9)]));

    assert_eq!(app.status_text(), "/ — 3 candidates");
}

/// The answer is the server's order, untouched: the rows are drawn in the
/// order they came, with the handle and the standing beside each name.
#[test]
fn the_top_people_draw_in_the_server_order_with_handles_and_standing() {
    let mut app = App::mock();
    start_user_search(&mut app, "");
    let first = candidate(MOCK_CHAT);
    let second = candidate(MOCK_CHAT + 99);
    assert!(app.apply_users("", vec![first.clone(), second.clone()]));

    let rows = frame_rows(&app);
    let at_first = row_of(&rows, &first.display_name).expect("the first person is drawn");
    let at_second = row_of(&rows, &second.display_name).expect("the second person is drawn");
    assert!(at_first < at_second, "server order is kept: {rows:?}");
    assert!(rows[at_first].contains("@user"), "{}", rows[at_first]);
    assert!(rows[at_first].contains("chat"), "{}", rows[at_first]);
    assert!(rows[at_second].contains("new"), "{}", rows[at_second]);
}

/// An empty answer is the label and nothing else: no overlay, no flash
/// asking the reader to type anything.
#[test]
fn an_empty_answer_says_no_candidates_and_draws_nothing() {
    let mut app = App::mock();
    start_user_search(&mut app, "");

    assert!(app.apply_users("", vec![]));

    assert_eq!(app.status_text(), "/ — no candidates");
    assert!(
        !frame_rows(&app).iter().any(|row| row.contains('@')),
        "no empty box is drawn over the list"
    );
}

/// A failed empty lookup names the failure on the status line; the reason is
/// flashed by the net layer, which owns the lookup's answer.
#[test]
fn a_failed_empty_lookup_names_the_reason_on_the_label() {
    let mut app = App::mock();
    start_user_search(&mut app, "");

    assert!(app.fail_users("", "offline".to_owned()));

    assert_eq!(
        app.status_text(),
        "/ — no candidates (search failed: offline)"
    );
}

/// `j` walks the top people and `Enter` opens the one highlighted, the same
/// as any other search.
#[test]
fn enter_on_a_top_person_opens_their_chat() {
    let mut app = App::mock();
    start_user_search(&mut app, "");
    let person = candidate(MOCK_CHAT + 99);
    assert!(app.apply_users("", vec![candidate(MOCK_CHAT), person.clone()]));

    app.handle_key(press(KeyCode::Char('j')));
    assert_eq!(app.user_search().selected(), 1);
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.current_chat_id(), person.user_id);
    assert!(!app.user_search().is_active(), "and the list is put away");
}

/// `Esc` puts the empty search away like any other.
#[test]
fn escape_clears_the_empty_search_too() {
    let mut app = App::mock();
    start_user_search(&mut app, "");
    assert!(app.apply_users("", vec![candidate(1)]));

    app.handle_key(press(KeyCode::Esc));

    assert!(!app.user_search().is_active());
    assert_eq!(app.user_search().candidates().len(), 0);
}

/// A top-people answer that arrives after the reader typed another query is
/// refused: the empty answer must not overwrite a newer search.
#[test]
fn a_late_top_people_answer_is_refused_after_a_typed_query() {
    let mut app = App::mock();
    start_user_search(&mut app, "");
    start_user_search(&mut app, "ada");

    assert!(!app.apply_users("", vec![candidate(1)]));
    assert_eq!(app.user_search().query(), Some("ada"));
    assert!(app.user_search().candidates().is_empty());
}

// ---- session migration --------------------------------------------------

#[test]
fn export_session_queues_the_path_and_asks_for_no_confirmation() {
    let mut app = App::mock();
    run_command_line(&mut app, "export-session /tmp/out.bin");

    assert_eq!(
        app.take_action(),
        Some(Action::ExportSession {
            path: "/tmp/out.bin".into()
        })
    );
    assert_eq!(app.ui.mode, Mode::Normal);
}

#[test]
fn import_session_confirms_before_anything_is_asked_for() {
    let mut app = App::mock();
    run_command_line(&mut app, "import-session /tmp/in.bin");

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert!(app.status_text().contains("/tmp/in.bin"));
    assert_eq!(app.take_action(), None, "nothing is asked for yet");

    app.handle_key(press(KeyCode::Char('y')));
    assert_eq!(
        app.take_action(),
        Some(Action::ImportSession {
            path: "/tmp/in.bin".into()
        })
    );
    assert_eq!(app.conversation.confirm, None);
}

#[test]
fn declining_the_import_asks_for_nothing() {
    let mut app = App::mock();
    run_command_line(&mut app, "import-session /tmp/in.bin");
    app.handle_key(press(KeyCode::Char('n')));

    assert_eq!(app.take_action(), None);
    assert_eq!(app.ui.mode, Mode::Normal);
}

#[test]
fn the_session_commands_refuse_a_missing_path() {
    for command in ["export-session", "import-session", "import-session   "] {
        let mut app = App::mock();
        run_command_line(&mut app, command);

        assert_eq!(app.ui.status, SESSION_PATH_USAGE, "{command}");
        assert_eq!(app.take_action(), None, "{command}");
        assert_eq!(app.conversation.confirm, None, "{command}");
    }
}

// ---- the session passphrase ----------------------------------------------

fn locked() -> App {
    let mut app = App::mock();
    app.session_key_required(false);
    app
}

#[test]
fn a_locked_session_opens_the_question_on_a_concealed_passphrase_line() {
    let app = locked();

    assert!(app.session.locked);
    assert_eq!(app.input.line.purpose(), PromptKind::Passphrase);
    assert!(app.input.line.concealed());
    assert_eq!(app.ui.focus, Focus::Input);
    assert_eq!(app.session.pass.as_ref().and_then(|p| p.bad.clone()), None);
}

#[test]
fn a_rejected_key_opens_the_question_with_the_refusal_kept() {
    let mut app = App::mock();
    app.session_key_required(true);

    let bad = app.session.pass.as_ref().and_then(|pass| pass.bad.clone());
    assert_eq!(bad.as_deref(), Some(PASS_BAD_FILE));
}

#[test]
fn submitting_a_passphrase_queues_it_and_waits_for_the_answer() {
    let mut app = locked();
    type_text(&mut app, "lantern");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(
        app.take_action(),
        Some(Action::SubmitSessionPassphrase {
            value: Secret::new("lantern".to_owned())
        })
    );
    assert!(app.session.pass.as_ref().is_some_and(|pass| pass.checking));
    assert_eq!(app.status_text(), PASS_CHECKING);

    app.handle_key(press(KeyCode::Enter));
    assert_eq!(app.take_action(), None, "a second ⏎ is refused");
}

#[test]
fn a_blank_passphrase_is_refused_and_asks_for_nothing() {
    let mut app = locked();
    type_text(&mut app, "  ");
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.take_action(), None);
    assert_eq!(app.ui.status, PASS_EMPTY);
    assert_eq!(app.input.line.purpose(), PromptKind::Passphrase);
}

#[test]
fn a_refusal_from_the_other_side_keeps_the_box_and_clears_the_line() {
    let mut app = locked();
    type_text(&mut app, "nope");
    app.handle_key(press(KeyCode::Enter));
    app.session_key_required(true);

    let pass = app.session.pass.as_ref().expect("the box stays");
    assert!(!pass.checking);
    assert_eq!(pass.bad.as_deref(), Some(PASS_BAD_FILE));
    assert!(app.input.line.is_empty());
    assert_eq!(app.input.line.purpose(), PromptKind::Passphrase);
}

#[test]
fn escape_leaves_the_session_locked_and_unlock_asks_again() {
    let mut app = locked();
    type_text(&mut app, "half");
    app.handle_key(press(KeyCode::Esc));

    assert!(app.session.pass.is_none());
    assert!(app.session.locked, "Esc does not unlock");
    assert_eq!(app.ui.status, PASS_STILL_LOCKED);
    assert!(app.input.line.is_empty(), "nothing typed is kept");
    assert_eq!(app.take_action(), None);

    run_command_line(&mut app, "unlock");
    assert!(app.session.pass.is_some());
    assert_eq!(app.input.line.purpose(), PromptKind::Passphrase);
}

#[test]
fn unlock_on_an_open_session_says_so() {
    let mut app = App::mock();
    run_command_line(&mut app, "unlock");

    assert_eq!(app.ui.status, PASS_OPEN_ALREADY);
    assert!(app.session.pass.is_none());
}

#[test]
fn unlocking_takes_the_box_down_and_says_so() {
    let mut app = locked();
    app.session_unlocked();

    assert!(!app.session.locked);
    assert!(app.session.pass.is_none());
    assert_eq!(app.ui.status, PASS_UNLOCKED);
}

#[test]
fn a_typed_passphrase_never_shows_in_debug_output() {
    let action = Action::SubmitSessionPassphrase {
        value: Secret::new("lantern".to_owned()),
    };
    assert!(!format!("{action:?}").contains("lantern"));
}

fn enter_secret(app: &mut App, text: &str) {
    type_text(app, text);
    app.handle_key(press(KeyCode::Enter));
}

/// `:passphrase`, `y`, and the two entries `first` and `again`.
fn change_passphrase(app: &mut App, first: &str, again: &str) {
    run_command_line(app, "passphrase");
    app.handle_key(press(KeyCode::Char('y')));
    enter_secret(app, first);
    enter_secret(app, again);
}

#[test]
fn passphrase_confirms_before_anything_is_asked() {
    let mut app = App::mock();
    run_command_line(&mut app, "passphrase");

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.status_text(), "Change the session passphrase? (y/n)");
    assert!(app.session.pass.is_none());

    app.handle_key(press(KeyCode::Char('n')));
    assert!(app.session.pass.is_none());
    assert_eq!(app.take_action(), None);
}

#[test]
fn yes_asks_for_the_new_passphrase_concealed_and_then_the_repeat() {
    let mut app = App::mock();
    run_command_line(&mut app, "passphrase");
    app.handle_key(press(KeyCode::Char('y')));

    assert_eq!(app.input.line.purpose(), PromptKind::NewPassphrase);
    assert!(app.input.line.concealed());
    enter_secret(&mut app, "fresh");
    assert_eq!(app.input.line.purpose(), PromptKind::RepeatPassphrase);
    assert!(app.input.line.concealed());
    assert_eq!(app.take_action(), None, "one entry changes nothing");
}

#[test]
fn matching_entries_queue_the_change() {
    let mut app = App::mock();
    change_passphrase(&mut app, "fresh", "fresh");

    assert_eq!(
        app.take_action(),
        Some(Action::ChangeSessionPassphrase {
            new: Secret::new("fresh".to_owned())
        })
    );
    assert!(app.session.pass.as_ref().is_some_and(|pass| pass.checking));
}

#[test]
fn entries_that_differ_change_nothing_and_start_over() {
    let mut app = App::mock();
    change_passphrase(&mut app, "fresh", "stale");

    assert_eq!(app.take_action(), None);
    assert_eq!(app.input.line.purpose(), PromptKind::NewPassphrase);
    let pass = app.session.pass.as_ref().expect("the box stays");
    assert_eq!(pass.bad.as_deref(), Some(PASS_DIFFER));
    assert!(pass.first.is_none(), "the first entry is forgotten");
}

#[test]
fn an_empty_new_passphrase_is_refused() {
    let mut app = App::mock();
    run_command_line(&mut app, "passphrase");
    app.handle_key(press(KeyCode::Char('y')));
    app.handle_key(press(KeyCode::Enter));

    assert_eq!(app.ui.status, PASS_EMPTY);
    assert_eq!(app.input.line.purpose(), PromptKind::NewPassphrase);
    assert_eq!(app.take_action(), None);
}

#[test]
fn escape_during_a_change_writes_nothing() {
    let mut app = App::mock();
    run_command_line(&mut app, "passphrase");
    app.handle_key(press(KeyCode::Char('y')));
    enter_secret(&mut app, "fresh");
    app.handle_key(press(KeyCode::Esc));

    assert!(app.session.pass.is_none());
    assert_eq!(app.ui.status, PASS_CANCEL_CHANGE);
    assert_eq!(app.take_action(), None);
}

#[test]
fn a_locked_session_refuses_the_change() {
    let mut app = locked();
    app.handle_key(press(KeyCode::Esc));
    run_command_line(&mut app, "passphrase");

    assert_eq!(app.ui.status, PASS_LOCKED);
    assert_eq!(app.ui.mode, Mode::Normal);
}

#[test]
fn the_result_of_a_change_is_the_box_and_esc_closes_it() {
    let mut app = App::mock();
    change_passphrase(&mut app, "fresh", "fresh");
    app.passphrase_changed(Ok(()));

    assert_eq!(app.ui.status, "Session passphrase changed.");
    assert!(
        app.session
            .pass
            .as_ref()
            .is_some_and(|pass| pass.done == Some(Ok(())))
    );
    app.handle_key(press(KeyCode::Esc));
    assert!(app.session.pass.is_none());

    let mut app = App::mock();
    change_passphrase(&mut app, "fresh", "fresh");
    app.passphrase_changed(Err("denied".to_owned()));
    assert_eq!(
        app.ui.status,
        "Session passphrase not changed: the file was left as it was."
    );
}

#[test]
fn a_local_name_wins_over_the_server_title_and_clearing_restores_it() {
    let mut app = App::mock();
    let server = app.chats()[0].title.clone();

    app.set_local_name(MOCK_CHAT, Some("  Countess  "));
    assert_eq!(app.chats()[0].title, "Countess");
    assert_eq!(app.local_names[&MOCK_CHAT].server, server);

    app.set_local_name(MOCK_CHAT, Some("Ada"));
    assert_eq!(app.chats()[0].title, "Ada");
    assert_eq!(app.local_names[&MOCK_CHAT].server, server);

    app.set_local_name(MOCK_CHAT, None);
    assert_eq!(app.chats()[0].title, server);
    assert!(!app.local_names.contains_key(&MOCK_CHAT));
}

#[test]
fn archiving_moves_a_chat_and_unarchiving_puts_it_back() {
    let mut app = App::mock();
    let title = app.chats()[1].title.clone();

    assert_eq!(app.set_archived(2, true), Some(title.clone()));
    assert!(app.chats().iter().all(|chat| chat.id != 2));
    assert!(app.list.archived.iter().any(|chat| chat.id == 2));

    assert_eq!(app.set_archived(2, false), Some(title));
    assert!(app.chats().iter().any(|chat| chat.id == 2));
    assert!(app.list.archived.is_empty());
}

#[test]
fn archiving_the_open_chat_closes_the_conversation() {
    let mut app = App::mock();
    assert_eq!(app.conversation.conversation.window.chat_id, MOCK_CHAT);

    app.set_archived(MOCK_CHAT, true);

    assert_eq!(app.conversation.conversation.window.chat_id, 0);
    assert!(app.chats().iter().all(|chat| chat.id != MOCK_CHAT));
}

#[test]
fn deleting_a_conversation_forgets_its_name_draft_and_archived_row() {
    let mut app = App::mock();
    app.set_local_name(2, Some("Grace"));
    app.drafts
        .restore(vec![(2, "half a thought".to_owned())], Vec::new());
    assert_eq!(app.drafts.snapshot(None).len(), 1);
    app.set_archived(2, true);

    app.remove_conversation(2);

    assert!(app.chats().iter().all(|chat| chat.id != 2));
    assert!(app.list.archived.iter().all(|chat| chat.id != 2));
    assert!(!app.local_names.contains_key(&2));
    assert!(app.drafts.snapshot(None).is_empty());
}

// ---- the chat and contact command surface ------------------------------

#[test]
fn archive_queues_the_highlighted_chat() {
    let mut app = App::mock();
    run_command_line(&mut app, "archive");

    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(matches!(
        app.take_action(),
        Some(Action::SetArchived {
            chat_id: MOCK_CHAT,
            archived: true
        })
    ));
}

#[test]
fn block_asks_first_and_then_queues_the_answer() {
    let mut app = App::mock();
    run_command_line(&mut app, "block");

    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.status_text(), "Block Ada Lovelace? (y/n)");
    assert!(app.take_action().is_none(), "nothing is sent before y");

    app.handle_key(press(KeyCode::Char('y')));
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(matches!(
        app.take_action(),
        Some(Action::SetBlocked { blocked: true, .. })
    ));
}

#[test]
fn cancelling_a_block_changes_nothing() {
    let mut app = App::mock();
    run_command_line(&mut app, "block");
    app.handle_key(press(KeyCode::Char('n')));

    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(app.take_action().is_none());
}

#[test]
fn delete_chat_carries_the_side_into_the_confirmation() {
    let mut app = App::mock();
    run_command_line(&mut app, "delete-chat both");

    assert_eq!(
        app.status_text(),
        "Delete this conversation for both sides? (y/n)"
    );
    app.handle_key(press(KeyCode::Char('y')));
    assert!(matches!(
        app.take_action(),
        Some(Action::DeleteConversation {
            chat_id: MOCK_CHAT,
            both: true,
            ..
        })
    ));
}

#[test]
fn rename_queues_a_local_name_without_asking() {
    let mut app = App::mock();
    run_command_line(&mut app, "rename Ada");

    assert_eq!(app.ui.mode, Mode::Normal);
    assert_eq!(app.ui.status, "renamed Ada");
    assert!(matches!(
        app.take_action(),
        Some(Action::SetLocalName { peer_id: MOCK_CHAT, name: Some(ref name) }) if name == "Ada"
    ));

    run_command_line(&mut app, "rename");
    assert_eq!(app.ui.status, "local name cleared");
    assert!(matches!(
        app.take_action(),
        Some(Action::SetLocalName {
            peer_id: MOCK_CHAT,
            name: None
        })
    ));
}

#[test]
fn report_defaults_to_other_and_refuses_a_token_it_does_not_know() {
    let mut app = App::mock();
    run_command_line(&mut app, "report");

    assert_eq!(
        app.status_text(),
        "Report Ada Lovelace to Telegram as other? (y/n)"
    );
    app.handle_key(press(KeyCode::Char('y')));
    assert!(matches!(
        app.take_action(),
        Some(Action::ReportPeer {
            reason: domain::report::ReportReason::Other,
            ..
        })
    ));

    run_command_line(&mut app, "report not-a-reason");
    assert_eq!(
        app.ui.status,
        "unknown report reason: not-a-reason — use spam, violence, …"
    );
    assert_eq!(app.ui.mode, Mode::Normal);
    assert!(app.take_action().is_none());
}

#[test]
fn contacts_opens_the_directory_and_asks_for_it() {
    let mut app = App::mock();
    run_command_line(&mut app, "contacts");

    assert!(app.conversation.contacts.is_active());
    assert_eq!(app.status_text(), "contacts — searching…");
    assert!(matches!(app.take_action(), Some(Action::FetchContacts)));
}

#[test]
fn contacts_enter_opens_the_card_of_the_person_under_the_cursor() {
    let mut app = App::mock();
    run_command_line(&mut app, "contacts");
    let _ = app.take_action();
    app.conversation
        .contacts
        .adopt(vec![domain::user::UserCandidate {
            user_id: 99,
            display_name: "Ada".to_owned(),
            username: Some("ada".to_owned()),
        }]);

    app.handle_key(press(KeyCode::Enter));

    assert!(!app.conversation.contacts.is_active());
    assert!(matches!(
        app.take_action(),
        Some(Action::FetchContact { peer_id: 99 })
    ));
    assert_eq!(app.card_subject().name(), "Ada");
}

#[test]
fn archived_says_how_many_it_holds_and_esc_closes_it() {
    let mut app = App::mock();
    run_command_line(&mut app, "archived");

    assert_eq!(app.ui.status, "archived — 0");
    assert!(!app.list.archived_is_open());
    assert!(app.take_action().is_none());
}

/// A card for somebody with no chat, opened from the contacts list.
fn card_of_a_stranger(app: &mut App) {
    run_command_line(app, "contacts");
    let _ = app.take_action();
    app.conversation
        .contacts
        .adopt(vec![domain::user::UserCandidate {
            user_id: 99,
            display_name: "Ada".to_owned(),
            username: Some("ada".to_owned()),
        }]);
    app.handle_key(press(KeyCode::Enter));
    let _ = app.take_action();
    app.set_contact(99, Some(false), Ok(crate::app::mock_account()));
}

#[test]
fn a_failed_profile_read_keeps_what_the_card_knew_about_blocking() {
    let mut app = App::mock();
    card_of_a_stranger(&mut app);
    app.set_contact(99, Some(true), Ok(crate::app::mock_account()));
    app.set_contact(99, None, Err("flood wait".to_owned()));

    assert!(
        crate::card::rows(&app)
            .iter()
            .all(|row| row.label != crate::card::BLOCK),
        "the unblock row is still on offer"
    );
    assert_eq!(
        app.profile.contact.as_ref().map(|c| c.blocked),
        Some(Some(true))
    );
}

#[test]
fn a_command_typed_on_a_card_acts_on_the_card_not_the_highlighted_chat() {
    let mut app = App::mock();
    card_of_a_stranger(&mut app);

    run_command_line(&mut app, "block");
    assert_eq!(app.ui.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Char('y')));
    assert!(matches!(
        app.take_action(),
        Some(Action::SetBlocked {
            peer_id: 99,
            blocked: true,
            ..
        })
    ));

    card_of_a_stranger(&mut app);
    run_command_line(&mut app, "archive");
    assert!(
        app.take_action().is_none(),
        "a person with no chat has none to archive"
    );
}

#[test]
fn mark_unread_refuses_a_person_without_a_chat() {
    let mut app = App::mock();
    card_of_a_stranger(&mut app);

    run_command_line(&mut app, "mark-unread");

    assert_eq!(
        app.ui.status,
        "nothing to act on: highlight a chat, open a conversation, or open a card"
    );
    assert_eq!(app.take_action(), None);
}

#[test]
fn mark_unread_refuses_when_no_chat_is_highlighted() {
    let mut app = App::mock();
    app.set_chats(Vec::new());

    run_command_line(&mut app, "mark-unread");

    assert_eq!(
        app.ui.status,
        "nothing to act on: highlight a chat, open a conversation, or open a card"
    );
    assert_eq!(app.take_action(), None);
}

#[test]
fn the_rename_row_prefills_the_card_name_and_renames_the_card_peer() {
    let mut app = App::mock();
    card_of_a_stranger(&mut app);
    let rows = crate::card::rows(&app);
    let rename = rows
        .iter()
        .position(|row| row.label == crate::card::RENAME)
        .expect("a contact card has a rename row");
    app.profile.handle_card_row(rename);
    app.handle_key(press(KeyCode::Char('d')));

    assert_eq!(app.input.line.text(), "rename Ada");
    type_text(&mut app, "x");
    app.handle_key(press(KeyCode::Enter));
    assert!(matches!(
        app.take_action(),
        Some(Action::SetLocalName { peer_id: 99, name: Some(ref name) }) if name == "Adax"
    ));
}

#[test]
fn an_open_contacts_list_lets_the_colon_through_and_archived_closes_it() {
    let mut app = App::mock();
    let archived = app.chats()[1].clone();
    app.list.install_archived(vec![archived]);
    run_command_line(&mut app, "contacts");
    let _ = app.take_action();
    assert!(app.conversation.contacts.is_active());

    run_command_line(&mut app, "archived");

    assert!(!app.conversation.contacts.is_active());
    assert!(app.list.archived_is_open());
}

#[test]
fn an_open_archive_ranks_above_a_search_on_the_status_line() {
    let mut app = App::mock();
    let archived = app.chats()[1].clone();
    app.list.install_archived(vec![archived]);
    app.handle_key(press(KeyCode::Char('/')));
    type_text(&mut app, "ada");
    app.handle_key(press(KeyCode::Enter));
    assert!(app.conversation.search.is_active());

    run_command_line(&mut app, "archived");

    assert_eq!(app.status_text(), "archived — 1");
}

#[test]
fn archiving_or_deleting_the_chat_of_the_card_closes_the_card() {
    let mut app = App::mock();
    for gone in [true, false] {
        app.ui.set_pane(Pane::Profile(ProfileId::User(2)));
        if gone {
            app.set_archived(2, true);
        } else {
            app.remove_conversation(2);
        }
        assert_eq!(app.ui.pane, Pane::Conversation);
    }
}

#[test]
fn deleting_the_last_archived_chat_closes_the_archive() {
    let mut app = App::mock();
    app.set_archived(2, true);
    run_command_line(&mut app, "archived");
    assert!(app.list.archived_is_open());

    app.remove_conversation(2);

    assert!(!app.list.archived_is_open());
}

#[test]
fn an_archived_alias_is_not_taken_for_the_server_title_on_a_second_pass() {
    let mut app = App::mock();
    let mut archived = vec![app.chats()[1].clone()];
    let id = archived[0].id;
    let server = archived[0].title.clone();
    app.local_names.insert(
        id,
        LocalName {
            text: "Ada".to_owned(),
            server: server.clone(),
        },
    );

    app.apply_local_names(&mut archived);
    app.set_archived_chats(archived);

    assert_eq!(app.local_names[&id].server, server);
    assert_eq!(app.list.archived[0].title, "Ada");
}

#[test]
fn clearing_the_alias_of_a_person_with_no_server_name_does_not_blank_the_card() {
    let mut app = App::mock();
    card_of_a_stranger(&mut app);
    "Countess".clone_into(&mut app.profile.contact.as_mut().expect("a card is open").name);
    app.local_names.insert(
        99,
        LocalName {
            text: "Countess".to_owned(),
            server: String::new(),
        },
    );

    app.set_local_name(99, None);

    assert_eq!(
        app.profile.contact.as_ref().map(|c| c.name.as_str()),
        Some("Countess")
    );
}

#[test]
fn opening_the_command_prompt_keeps_the_draft() {
    let mut app = App::mock();
    draft_then_leave(&mut app, "unsent words");
    app.handle_key(press(KeyCode::Char(':')));
    assert_eq!(app.input.line.purpose(), PromptKind::Command);
    assert!(app.input.line.is_empty());
    app.handle_key(press(KeyCode::Esc));
    assert_eq!(app.input.line.text(), "unsent words");
    assert_eq!(app.input.line.purpose(), PromptKind::Message);
}

#[test]
fn opening_search_and_escaping_keeps_the_draft() {
    for key in ['/', '?'] {
        let mut app = App::mock();
        draft_then_leave(&mut app, "unsent words");
        app.handle_key(press(KeyCode::Char(key)));
        app.handle_key(press(KeyCode::Esc));
        assert_eq!(app.input.line.text(), "unsent words");
        assert_eq!(app.input.line.purpose(), PromptKind::Message);
    }
}

#[test]
fn a_submitted_command_leaves_the_draft_parked() {
    let mut app = App::mock();
    draft_then_leave(&mut app, "unsent words");
    let chat_id = app.conversation.conversation.window.chat_id;
    app.handle_key(press(KeyCode::Char(':')));
    type_text(&mut app, "settings");
    app.handle_key(press(KeyCode::Enter));
    assert_eq!(
        app.drafts
            .drafts
            .get(&chat_id)
            .map(crate::line::LineEditor::text),
        Some("unsent words")
    );
    assert_ne!(app.input.line.text(), "unsent words");
    assert!(drafted(&app));
    app.handle_key(press(KeyCode::Char('i')));
    assert_eq!(app.input.line.text(), "unsent words");
}

#[test]
fn discard_asks_and_removes_the_parked_draft() {
    let mut app = App::mock();
    draft_then_leave(&mut app, "unsent words");
    let chat_id = app.conversation.conversation.window.chat_id;
    assert!(app.drafts.note_read(chat_id, 120));
    run_command_line(&mut app, "discard");
    assert_eq!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.status_text(), DISCARD_PROMPT);
    app.handle_key(press(KeyCode::Char('y')));
    assert!(!app.drafts.drafts.contains_key(&chat_id));
    assert_eq!(app.drafts.recent_read_marks(10), vec![(chat_id, 120)]);
    assert!(app.input.line.is_empty());
    assert!(app.take_action().is_none());
}

#[test]
fn reply_edit_and_paste_preserve_a_parked_draft() {
    for key in [KeyCode::Char('r'), KeyCode::Char('e')] {
        let mut app = App::mock();
        let chat_id = app.conversation.conversation.window.chat_id;
        app.drafts
            .restore(vec![(chat_id, "parked words".to_owned())], Vec::new());
        app.handle_key(press(key));
        assert_eq!(app.drafts.drafts[&chat_id].text(), "parked words");
        assert!(app.input.line.is_empty());
        assert_eq!(
            app.ui.status,
            "A draft is waiting: i to continue, :discard."
        );
        app.handle_key(press(KeyCode::Char('i')));
        assert_eq!(app.input.line.text(), "parked words");
    }

    let mut app = App::mock();
    let chat_id = app.conversation.conversation.window.chat_id;
    app.drafts
        .restore(vec![(chat_id, "parked words".to_owned())], Vec::new());
    app.conversation.register = crate::app::Register::set(vec!["paste".to_owned()]);
    app.handle_key(press(KeyCode::Char('p')));
    assert_eq!(app.input.line.text(), "parked wordspaste");
    assert!(!app.drafts.drafts.contains_key(&chat_id));
}

#[test]
fn a_refused_global_search_does_not_park() {
    let mut app = App::mock();
    draft_then_leave(&mut app, "unsent words");
    let chat_id = app.conversation.conversation.window.chat_id;
    app.handle_key(press(KeyCode::Char(':')));
    type_text(&mut app, "settings");
    app.handle_key(press(KeyCode::Enter));
    assert!(app.drafts.drafts.contains_key(&chat_id));
    app.conversation.user_search.begin("ada");
    app.handle_key(press(KeyCode::Char('?')));
    assert_eq!(app.drafts.drafts[&chat_id].text(), "unsent words");
}

#[test]
fn cancelling_discard_restores_the_draft() {
    for answer in [KeyCode::Char('n'), KeyCode::Esc] {
        let mut app = App::mock();
        draft_then_leave(&mut app, "unsent words");
        run_command_line(&mut app, "discard");
        app.handle_key(press(answer));
        assert_eq!(app.input.line.text(), "unsent words");
        assert_eq!(app.ui.mode, Mode::Normal);
    }
}

#[test]
fn discard_without_a_draft_refuses() {
    let mut app = App::mock();
    run_command_line(&mut app, "discard");
    assert_ne!(app.ui.mode, Mode::Confirm);
    assert_eq!(app.ui.status, "no draft to discard");
}

#[test]
fn cancelling_discard_restores_the_reply_subject() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('r')));
    let target = app.conversation.reply_to.expect("reply target");
    type_text(&mut app, "reply words");
    app.handle_key(press(KeyCode::Esc));
    app.handle_key(press(KeyCode::Esc));
    run_command_line(&mut app, "discard");
    app.handle_key(press(KeyCode::Char('n')));
    assert_eq!(app.input.line.text(), "reply words");
    assert_eq!(app.input.line.purpose(), PromptKind::Reply);
    assert_eq!(app.conversation.reply_to, Some(target));
}

// ---- a hidden chat list ----------------------------------------------

/// Whether the frame's row `y` is a border that runs from column 0 to the
/// last column, which only a panel as wide as the body does.
fn spans_the_frame(rows: &[String], y: usize) -> bool {
    rows[y].starts_with('┌') && rows[y].ends_with('┐') && rows[y].matches('┌').count() == 1
}

#[test]
fn a_hidden_chat_list_gives_the_conversation_the_whole_body() {
    let mut app = App::mock();
    let shown = frame_rows(&app);
    assert!(!spans_the_frame(&shown, 0), "the list shares the top row");

    app.ui.chat_list_hidden = true;
    let rows = frame_rows(&app);

    assert!(
        spans_the_frame(&rows, 0),
        "the conversation panel runs from column 0 to 79: {rows:#?}"
    );
}

#[test]
fn the_new_chat_overlay_is_drawn_over_the_body_while_the_list_is_hidden() {
    let mut app = App::mock();
    start_user_search(&mut app, "ada");
    assert!(app.apply_users(
        "ada",
        vec![UserCandidate {
            user_id: MOCK_CHAT + 900,
            display_name: "Ada Byron".to_owned(),
            username: Some("abyron".to_owned()),
        }]
    ));
    app.ui.chat_list_hidden = true;

    let rows = frame_rows(&app);
    let top =
        row_of(&rows, "New chat").unwrap_or_else(|| panic!("the overlay is drawn: {rows:#?}"));

    assert!(rows[top].starts_with("┌ New chat"), "{rows:#?}");
    assert!(spans_the_frame(&rows, top), "{rows:#?}");
}

#[test]
fn the_directory_overlay_is_drawn_over_the_body_while_the_list_is_hidden() {
    let mut app = App::mock();
    app.conversation.contacts.begin();
    app.conversation.contacts.adopt(vec![UserCandidate {
        user_id: 9_999,
        display_name: "Zed Zeta".to_owned(),
        username: Some("zed".to_owned()),
    }]);
    app.ui.chat_list_hidden = true;

    let rows = frame_rows(&app);
    let top =
        row_of(&rows, "Contacts · 1").unwrap_or_else(|| panic!("the overlay is drawn: {rows:#?}"));

    assert!(rows[top].starts_with("┌ Contacts"), "{rows:#?}");
    assert!(spans_the_frame(&rows, top), "{rows:#?}");
}

#[test]
fn the_archive_overlay_is_drawn_over_the_body_while_the_list_is_hidden() {
    let mut app = App::mock();
    let archived = app.chats()[1].clone();
    app.list.install_archived(vec![archived]);
    app.list.open_archived();
    app.ui.chat_list_hidden = true;

    let rows = frame_rows(&app);
    let top =
        row_of(&rows, "Archived · 1").unwrap_or_else(|| panic!("the overlay is drawn: {rows:#?}"));

    assert!(rows[top].starts_with("┌ Archived"), "{rows:#?}");
    assert!(spans_the_frame(&rows, top), "{rows:#?}");
}

/// The focus after each of `n` presses of `key`.
fn focus_after(app: &mut App, key: KeyCode, n: usize) -> Vec<Focus> {
    (0..n)
        .map(|_| {
            app.handle_key(press(key));
            app.ui.focus
        })
        .collect()
}

#[test]
fn ctrl_b_hides_the_chat_list_and_gives_the_conversation_the_whole_body() {
    let mut app = App::mock();
    assert!(!app.ui.chat_list_hidden);

    app.handle_key(press_ctrl('b'));
    assert!(app.ui.chat_list_hidden);
    assert!(
        spans_the_frame(&frame_rows(&app), 0),
        "the panel reaches both edges"
    );

    app.handle_key(press_ctrl('b'));
    assert!(!app.ui.chat_list_hidden);
    let rows = frame_rows(&app);
    assert!(!spans_the_frame(&rows, 0));
    assert_eq!(rows[0].matches('┌').count(), 2, "the list is back");
}

#[test]
fn the_builder_starts_the_chat_list_hidden() {
    let app = App::new().with_chat_list(true);
    assert!(app.ui.chat_list_hidden);
    assert!(!App::new().ui.chat_list_hidden, "and shown by default");
}

#[test]
fn ctrl_b_from_the_chat_list_lands_on_the_conversation() {
    let mut app = on_the_chat_list();

    app.handle_key(press_ctrl('b'));

    assert!(app.ui.chat_list_hidden);
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.ui.mode, Mode::Normal);
}

#[test]
fn tab_skips_the_hidden_chat_list() {
    let mut app = App::mock();
    app.handle_key(press_ctrl('b'));

    assert_eq!(
        focus_after(&mut app, KeyCode::Tab, 3),
        [Focus::Input, Focus::Conversation, Focus::Input]
    );
    app.handle_key(press_ctrl('w'));
    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(
        focus_after(&mut app, KeyCode::BackTab, 3),
        [Focus::Input, Focus::Conversation, Focus::Input]
    );
}

#[test]
fn h_stays_in_the_conversation_while_the_list_is_hidden() {
    let mut app = App::mock();
    app.handle_key(press_ctrl('b'));

    app.handle_key(press(KeyCode::Char('h')));

    assert_eq!(app.ui.focus, Focus::Conversation);
    assert_eq!(app.ui.mode, Mode::Normal);
}

#[test]
fn ctrl_w_h_on_a_card_stays_in_the_conversation_while_the_list_is_hidden() {
    let mut app = profile();
    app.handle_key(press_ctrl('b'));

    app.handle_key(press_ctrl('w'));
    app.handle_key(press(KeyCode::Char('h')));

    assert_eq!(app.ui.focus, Focus::Conversation);
}

#[test]
fn the_hidden_list_stays_hidden_across_a_chat_change() {
    let mut app = App::mock();
    app.handle_key(press_ctrl('b'));

    app.select_chat(1);

    assert!(app.ui.chat_list_hidden);
    assert!(spans_the_frame(&frame_rows(&app), 0));
}

#[test]
fn a_half_written_line_survives_two_toggles() {
    let mut app = App::mock();
    app.handle_key(press(KeyCode::Char('i')));
    type_text(&mut app, "half a th");

    app.handle_key(press_ctrl('b'));
    app.handle_key(press_ctrl('b'));

    assert_eq!(app.input.line.text(), "half a th");
    assert_eq!(app.ui.focus, Focus::Input);
}

#[test]
fn a_sign_in_flow_draws_the_chat_list_even_when_it_was_hidden() {
    let mut app = App::mock();
    app.session.credentials_configured = true;
    app.handle_key(press_ctrl('b'));

    app.begin_signin();

    assert!(!app.ui.chat_list_hidden);
    assert!(
        !spans_the_frame(&frame_rows(&app), 0),
        "the column is drawn"
    );
    // The flow's paused surface is on the list, so the key that would hide
    // the list is answered and does nothing while the flow runs.
    app.handle_key(press_ctrl('b'));
    assert!(!app.ui.chat_list_hidden);
    app.handle_key(press_ctrl('w'));
    assert_eq!(
        app.ui.focus,
        Focus::ChatList,
        "the paused flow is reachable"
    );
}
