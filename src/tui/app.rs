//! Full-screen terminal client for a daemon-owned agent session (Vikunja #1331).
//!
//! Rendering and input consume only canonical daemon state through
//! [`TuiSession`]. Providers, tools, approvals, persistence, and turn tasks stay
//! in the session daemon.

use std::time::Duration;

use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use ratatui::Terminal;

use crate::session_controller::{
    ControllerSendError, SessionControllerCommand, SessionControllerHandle,
};
use crate::session_protocol::{ClientCapability, RuntimeOptionSpec, RuntimeValue, TurnStatus};

use super::commands::{approval_from_key, parse_command, UiCommand, HELP_TEXT};
use super::input::{
    apply_scroll_action, Composer, ComposerHistory, InputMode, TranscriptScroll, VimScrollKeys,
};
use super::session::{TuiSession, TuiSessionUpdate};
use super::terminal::{install_panic_hook, TerminalGuard};

const RENDER_INTERVAL: Duration = Duration::from_millis(50);

/// Gates the periodic render tick on whether anything actually changed.
///
/// The tick exists only to coalesce streaming session updates into a bounded
/// redraw cadence — every terminal-input path draws immediately and does not
/// rely on it. Rendering is a pure function of session state, with no
/// animation, so a tick with no session update since the last draw would
/// repaint an identical frame. Doing that 20 times a second cost ~50% of a
/// core on an idle 90-message session (vikunja #1741).
#[derive(Default)]
struct RenderGate {
    dirty: bool,
}

impl RenderGate {
    /// Record that session state changed and a redraw is owed.
    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether this tick must draw, clearing the debt. Several updates
    /// arriving between two ticks collapse into a single draw.
    fn take_due(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }
}

/// Runtime inputs resolved before entering raw terminal mode.
pub struct TuiOptions {
    pub initial_prompt: Option<String>,
    pub no_color: bool,
    pub model_override: Option<String>,
    pub history_entries: usize,
    pub command_timeout: Duration,
    pub controller_factory: Option<super::session::ControllerFactory>,
    pub switch_policy: super::session::SwitchPolicy,
}

/// Attach the full-screen UI to one daemon-owned session.
pub async fn run(controller: SessionControllerHandle, options: TuiOptions) -> anyhow::Result<()> {
    let mut session = TuiSession::attach_with_switching(
        controller,
        options.command_timeout,
        options.controller_factory,
        options.switch_policy,
    )
    .await?;

    if let Some(model) = options.model_override.as_deref() {
        let candidate = RuntimeValue::String(model.to_string());
        let option = session
            .state()
            .runtime_options()
            .iter()
            .find(|option| option.id == "model")
            .ok_or_else(|| anyhow::anyhow!("the daemon does not advertise a model option"))?;
        if !option.accepts(&candidate) {
            anyhow::bail!("model '{model}' is not offered by the running session daemon");
        }
        session
            .set_config("model", candidate)
            .await
            .map_err(|error| anyhow::anyhow!("failed to apply model override: {error}"))?;
    }

    let initial_prompt = options
        .initial_prompt
        .filter(|prompt| !prompt.trim().is_empty());
    if let Some(prompt) = initial_prompt.as_ref() {
        if !is_quiescent(session.state().turn_status()) {
            anyhow::bail!("new daemon session was not idle; initial prompt was not sent");
        }
        session
            .send(SessionControllerCommand::Prompt {
                text: prompt.clone(),
            })
            .await
            .map_err(|error| anyhow::anyhow!("failed to queue initial prompt: {error:?}"))?;
    }

    let mut guard = TerminalGuard::enter()?;
    install_panic_hook();
    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut composer = Composer::default();
    let mut history = ComposerHistory::new(options.history_entries);
    if let Some(prompt) = initial_prompt {
        history.record(prompt);
    }
    let mut scroll = TranscriptScroll::default();
    // run_event_loop owns EventStream. Returning drops its reader before this
    // frame restores cursor/raw/alternate-screen state on every exit path.
    let outcome = run_event_loop(
        &mut terminal,
        &mut composer,
        &mut history,
        &mut scroll,
        options.no_color,
        &mut session,
    )
    .await;

    let show_cursor = terminal.show_cursor();
    guard.restore();
    let stop_result = match &outcome {
        Ok(TuiExit::Stop) => session.stop().await.map_err(|error| {
            anyhow::anyhow!(
                "session stop was not confirmed; the daemon session may still be running: {error}"
            )
        }),
        Ok(TuiExit::Detach) | Err(_) => Ok(()),
    };
    session.shutdown().await;
    match outcome {
        Err(error) => Err(error),
        Ok(_) => {
            stop_result?;
            show_cursor.map_err(Into::into)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiExit {
    Detach,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComposerKeyOutcome {
    Unhandled,
    Navigated,
    Edited,
}

fn handle_composer_key(key: KeyEvent, composer: &mut Composer) -> ComposerKeyOutcome {
    match key.code {
        KeyCode::Enter
            if key
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
        {
            composer.insert_char('\n');
            ComposerKeyOutcome::Edited
        }
        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            composer.insert_char('\n');
            ComposerKeyOutcome::Edited
        }
        KeyCode::Backspace => {
            composer.backspace();
            ComposerKeyOutcome::Edited
        }
        KeyCode::Delete => {
            composer.delete();
            ComposerKeyOutcome::Edited
        }
        KeyCode::Left => {
            composer.move_left();
            ComposerKeyOutcome::Navigated
        }
        KeyCode::Right => {
            composer.move_right();
            ComposerKeyOutcome::Navigated
        }
        KeyCode::Home => {
            composer.move_home();
            ComposerKeyOutcome::Navigated
        }
        KeyCode::End => {
            composer.move_end();
            ComposerKeyOutcome::Navigated
        }
        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            composer.insert_char(ch);
            ComposerKeyOutcome::Edited
        }
        _ => ComposerKeyOutcome::Unhandled,
    }
}

fn handle_vertical_composer_key(
    code: KeyCode,
    composer: &mut Composer,
    history: &mut ComposerHistory,
) -> bool {
    match code {
        KeyCode::Up if composer.move_up() => {}
        KeyCode::Up => {
            if let Some(previous) = history.previous(composer.as_str()) {
                composer.replace(previous);
            }
        }
        KeyCode::Down if composer.move_down() => {}
        KeyCode::Down => {
            if let Some(next) = history.next() {
                composer.replace(next);
            }
        }
        _ => return false,
    }
    true
}

async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    composer: &mut Composer,
    history: &mut ComposerHistory,
    scroll: &mut TranscriptScroll,
    no_color: bool,
    session: &mut TuiSession,
) -> anyhow::Result<TuiExit> {
    let mut mode = InputMode::Insert;
    let mut vim_keys = VimScrollKeys::default();
    let mut terminal_events = EventStream::new();
    let mut render_tick = tokio::time::interval(RENDER_INTERVAL);
    render_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut render_gate = RenderGate::default();
    render_tick.tick().await;
    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
    loop {
        enum LoopInput {
            Session(TuiSessionUpdate),
            Terminal(std::io::Result<Event>),
            TerminalClosed,
            Render,
        }
        let input = tokio::select! {
            // Human input and the bounded render cadence intentionally outrank
            // model-token updates so a hot session stream cannot starve local
            // control. This is a responsiveness invariant, not a fairness
            // micro-optimization.
            biased;
            event = terminal_events.next() => match event {
                Some(event) => LoopInput::Terminal(event),
                None => LoopInput::TerminalClosed,
            },
            _ = render_tick.tick() => LoopInput::Render,
            update = session.next_update() => LoopInput::Session(update),
        };
        let event = match input {
            LoopInput::Session(update) => {
                match update {
                    TuiSessionUpdate::Updated => render_gate.mark_dirty(),
                    TuiSessionUpdate::Failed(message) => {
                        anyhow::bail!("{message}");
                    }
                    TuiSessionUpdate::Detached | TuiSessionUpdate::Stopped => {
                        return Ok(TuiExit::Detach);
                    }
                }
                continue;
            }
            LoopInput::Terminal(event) => event?,
            LoopInput::TerminalClosed => return Ok(TuiExit::Detach),
            LoopInput::Render => {
                if render_gate.take_due() {
                    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
                }
                continue;
            }
        };
        match event {
            Event::Key(key) if accepts_key(key) => {
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    interrupt(session);
                    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
                    continue;
                }
                if handle_approval_key(key, session) {
                    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
                    continue;
                }
                if let Some(panel) = session.preview.as_mut() {
                    if let Some(editor) = panel.editor.as_mut() {
                        match key.code {
                            KeyCode::Esc => {
                                session.preview = None;
                                queue(
                                    session,
                                    SessionControllerCommand::CancelCompactionPreview,
                                    "cancel_compaction_preview",
                                );
                            }
                            KeyCode::Enter if key.modifiers.is_empty() => {
                                if !editor.as_str().trim().is_empty() {
                                    let summary = editor.as_str().to_owned();
                                    let Some(draft_id) = panel.draft_id.clone() else {
                                        session.preview = None;
                                        notice(
                                            session,
                                            "Apply unavailable; request a new preview.",
                                        );
                                        continue;
                                    };
                                    if session
                                        .try_send(SessionControllerCommand::ApplyCompaction {
                                            draft_id,
                                            summary,
                                        })
                                        .is_ok()
                                    {
                                        session.preview = None;
                                    } else {
                                        notice(session, "Apply unavailable; draft retained.");
                                    }
                                }
                            }
                            KeyCode::Up => {
                                editor.move_up();
                            }
                            KeyCode::Down => {
                                editor.move_down();
                            }
                            _ => {
                                handle_composer_key(key, editor);
                            }
                        }
                    } else {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('q') => {
                                let cancel = panel.turns.is_none() || panel.draft_id.is_some();
                                session.preview = None;
                                if cancel {
                                    queue(
                                        session,
                                        SessionControllerCommand::CancelCompactionPreview,
                                        "cancel_compaction_preview",
                                    );
                                }
                            }
                            KeyCode::Char('e') if panel.draft_id.is_some() => {
                                let mut editor = Composer::default();
                                editor.replace(panel.summary.clone());
                                panel.editor = Some(editor);
                            }
                            KeyCode::Down => panel.scroll = panel.scroll.saturating_add(1),
                            KeyCode::Up => panel.scroll = panel.scroll.saturating_sub(1),
                            _ => {}
                        }
                    }
                    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
                    continue;
                }
                if let Some(offset) = session.context_panel.as_mut() {
                    match key.code {
                        KeyCode::Up => *offset = offset.saturating_sub(1),
                        KeyCode::Down => {
                            *offset = offset
                                .saturating_add(1)
                                .min(crate::context_metrics::ContextBreakdown::MAX_PANEL_ROWS)
                        }
                        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                            session.context_panel = None
                        }
                        _ => {}
                    }
                    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
                    continue;
                }
                if key.code == KeyCode::Esc {
                    mode = match mode {
                        InputMode::Insert => InputMode::Scroll,
                        InputMode::Scroll => InputMode::Insert,
                    };
                    vim_keys.reset();
                    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
                    continue;
                }
                if mode == InputMode::Scroll {
                    handle_scroll_key(key, terminal, scroll, &mut mode, &mut vim_keys)?;
                    draw_tui(terminal, composer, scroll, no_color, session, mode)?;
                    continue;
                }
                match handle_composer_key(key, composer) {
                    ComposerKeyOutcome::Edited => {
                        history.reset_navigation();
                    }
                    ComposerKeyOutcome::Navigated => {}
                    ComposerKeyOutcome::Unhandled
                        if handle_vertical_composer_key(key.code, composer, history) => {}
                    ComposerKeyOutcome::Unhandled => match key.code {
                        KeyCode::Enter => {
                            let line = composer.take();
                            if let Some(exit) =
                                handle_command(parse_command(&line), session, history, scroll)
                            {
                                return Ok(exit);
                            }
                        }
                        KeyCode::PageUp => scroll.page_up(transcript_page_height(terminal)?),
                        KeyCode::PageDown => scroll.page_down(transcript_page_height(terminal)?),
                        _ => {}
                    },
                }
            }
            Event::Paste(text) => {
                if let Some(editor) = session.preview.as_mut().and_then(|p| p.editor.as_mut()) {
                    editor.insert_str(&super::render::sanitize(&text));
                } else if session.context_panel.is_some() || session.preview.is_some() {
                    continue;
                } else {
                    composer.insert_str(&text);
                    history.reset_navigation();
                }
            }
            Event::Resize(_, _)
            | Event::FocusGained
            | Event::FocusLost
            | Event::Mouse(_)
            | Event::Key(_) => {}
        }
        draw_tui(terminal, composer, scroll, no_color, session, mode)?;
    }
}

fn draw_tui(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    composer: &Composer,
    scroll: &TranscriptScroll,
    no_color: bool,
    session: &TuiSession,
    mode: InputMode,
) -> anyhow::Result<()> {
    terminal.draw(|frame| {
        super::render_with_options(
            session.state(),
            composer.as_str(),
            frame.area(),
            frame.buffer_mut(),
            super::RenderOptions {
                no_color,
                context_panel: session.context_panel,
                scroll_from_bottom: scroll.bottom_offset(),
                scroll_mode: mode == InputMode::Scroll,
                allow_always_granted: session.has_capability(ClientCapability::ApproveAlways),
                composer_cursor: Some(composer.cursor()),
                keyboard_enhanced: super::terminal::keyboard_enhancement_active(),
            },
        );
        if session.context_panel.is_none() && session.state().active_approval().is_none() {
            if let Some(panel) = &session.preview {
                super::render::render_compaction_preview(panel, frame.area(), frame.buffer_mut());
                return;
            }
            if let Some(position) = super::composer_cursor_position_at(
                composer.as_str(),
                composer.cursor(),
                frame.area(),
            ) {
                frame.set_cursor_position(position);
            }
        }
    })?;
    Ok(())
}

fn handle_command(
    command: UiCommand,
    session: &mut TuiSession,
    history: &mut ComposerHistory,
    scroll: &mut TranscriptScroll,
) -> Option<TuiExit> {
    let quiescent = is_quiescent(session.state().turn_status());
    match command {
        UiCommand::Prompt(prompt) if !prompt.is_empty() && quiescent => {
            history.record(prompt.clone());
            scroll.jump_to_end();
            queue(
                session,
                SessionControllerCommand::Prompt { text: prompt },
                "prompt",
            );
        }
        UiCommand::Prompt(prompt) if !prompt.is_empty() => {
            notice(session, "a turn is already running; wait or interrupt it");
        }
        UiCommand::Quit | UiCommand::Detach => return Some(TuiExit::Detach),
        UiCommand::StopSession if session.has_capability(ClientCapability::Stop) => {
            return Some(TuiExit::Stop);
        }
        UiCommand::StopSession => {
            notice(session, "stop capability was not granted for this session");
        }
        UiCommand::Interrupt => interrupt(session),
        UiCommand::Help => notice(session, HELP_TEXT),
        UiCommand::Context => session.context_panel = Some(0),
        UiCommand::Model(Some(model)) if quiescent => {
            let candidate = RuntimeValue::String(model.clone());
            let accepted = session
                .state()
                .runtime_options()
                .iter()
                .find(|option| option.id == "model")
                .is_some_and(|option| option.accepts(&candidate));
            if accepted {
                queue(
                    session,
                    SessionControllerCommand::SetConfig {
                        config_id: "model".to_string(),
                        value: candidate,
                    },
                    "model change",
                );
            } else {
                notice(
                    session,
                    format!("model '{model}' is not offered by the daemon"),
                );
            }
        }
        UiCommand::Model(None) => {
            let models = model_choices(session);
            let text = if models.is_empty() {
                "the daemon advertises no model choices".to_string()
            } else {
                format!("models: {}", models.join(", "))
            };
            notice(session, text);
        }
        UiCommand::Clear if quiescent => {
            queue(
                session,
                SessionControllerCommand::ClearHistory,
                "clear history",
            );
        }
        UiCommand::Usage if quiescent => {
            queue(session, SessionControllerCommand::GetUsage, "usage");
        }
        UiCommand::Clear | UiCommand::Usage => {
            notice(session, "command unavailable while a turn is running");
        }
        UiCommand::Compact => queue(
            session,
            SessionControllerCommand::PreviewCompaction,
            "preview_compaction",
        ),
        UiCommand::Unknown(command) => notice(session, format!("unknown command: {command}")),
        UiCommand::Model(Some(_)) => {
            notice(session, "command unavailable while a turn is running");
        }
        UiCommand::Prompt(_) => {}
    }
    None
}

fn handle_approval_key(key: KeyEvent, session: &mut TuiSession) -> bool {
    let Some(request) = session.state().active_approval().cloned() else {
        return false;
    };
    let KeyCode::Char(ch) = key.code else {
        return true;
    };
    if let Some(decision) = approval_from_key(ch, session.allow_always_available()) {
        queue(
            session,
            SessionControllerCommand::Approve {
                approval_id: request.id,
                decision,
            },
            "approval",
        );
    }
    true
}

fn interrupt(session: &mut TuiSession) {
    if is_quiescent(session.state().turn_status()) {
        notice(session, "no turn is running");
    } else {
        queue(session, SessionControllerCommand::Interrupt, "interrupt");
    }
}

fn queue(session: &mut TuiSession, command: SessionControllerCommand, operation: &str) {
    if let Err(error) = session.try_send(command) {
        let reason = match error {
            ControllerSendError::Backpressure => "controller queue is full",
            ControllerSendError::Closed => "controller is closed",
            ControllerSendError::SwitchInProgress => "switch_in_progress",
            ControllerSendError::OperationInFlight => "operation already in flight",
        };
        notice(session, format!("{operation} failed: {reason}"));
    }
}

fn notice(session: &mut TuiSession, text: impl Into<String>) {
    session.state_mut().push_system_message(text);
}

fn model_choices(session: &TuiSession) -> Vec<String> {
    session
        .state()
        .runtime_options()
        .iter()
        .find(|option| option.id == "model")
        .and_then(|option| match &option.spec {
            RuntimeOptionSpec::Select { choices } => {
                Some(choices.iter().map(|choice| choice.id.clone()).collect())
            }
            RuntimeOptionSpec::Boolean | RuntimeOptionSpec::Integer { .. } => None,
        })
        .unwrap_or_default()
}

fn is_quiescent(status: TurnStatus) -> bool {
    matches!(status, TurnStatus::Idle | TurnStatus::Cancelled)
}

fn handle_scroll_key(
    key: KeyEvent,
    terminal: &Terminal<CrosstermBackend<std::io::Stdout>>,
    scroll: &mut TranscriptScroll,
    mode: &mut InputMode,
    vim_keys: &mut VimScrollKeys,
) -> anyhow::Result<()> {
    if handle_scroll_boundary_key(key.code, scroll) {
        return Ok(());
    }
    match key.code {
        KeyCode::Char(ch) => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            if let Some(action) = vim_keys.interpret(ch, ctrl) {
                let page = transcript_page_height(terminal)?;
                if apply_scroll_action(scroll, action, page) {
                    *mode = InputMode::Insert;
                }
            }
        }
        KeyCode::Up => scroll.line_up(),
        KeyCode::Down => scroll.line_down(),
        KeyCode::PageUp => scroll.page_up(transcript_page_height(terminal)?),
        KeyCode::PageDown => scroll.page_down(transcript_page_height(terminal)?),
        _ => {}
    }
    Ok(())
}

fn handle_scroll_boundary_key(code: KeyCode, scroll: &mut TranscriptScroll) -> bool {
    match code {
        KeyCode::Home => scroll.jump_to_start(),
        KeyCode::End => scroll.jump_to_end(),
        _ => return false,
    }
    true
}

fn transcript_page_height(
    terminal: &Terminal<CrosstermBackend<std::io::Stdout>>,
) -> anyhow::Result<usize> {
    let size = terminal.size()?;
    let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
    Ok(usize::from(
        super::render::tui_layout(area)[0].height.max(1),
    ))
}

fn accepts_key(key: KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// vikunja #1741: an idle session must not redraw. The periodic render
    /// tick exists only to coalesce streaming session updates — every input
    /// path draws immediately — so a tick with no update since the last draw
    /// has nothing to show.
    #[test]
    fn idle_render_tick_does_not_draw() {
        let mut gate = RenderGate::default();

        assert!(
            !gate.take_due(),
            "a tick with no session update must not draw"
        );
        assert!(!gate.take_due(), "and must keep not drawing while idle");
    }

    #[test]
    fn a_session_update_arms_exactly_one_draw() {
        let mut gate = RenderGate::default();

        gate.mark_dirty();

        assert!(gate.take_due(), "the tick after an update must draw");
        assert!(
            !gate.take_due(),
            "the next tick must not redraw the same state"
        );
    }

    /// Several updates between two ticks collapse into one draw: that
    /// coalescing is the render tick's whole purpose.
    #[test]
    fn updates_between_ticks_coalesce_into_one_draw() {
        let mut gate = RenderGate::default();

        gate.mark_dirty();
        gate.mark_dirty();
        gate.mark_dirty();

        assert!(gate.take_due());
        assert!(!gate.take_due());
    }

    #[test]
    fn composer_key_mapping_navigates_and_edits_at_cursor() {
        let mut composer = Composer::default();
        composer.insert_str("helo");
        assert_eq!(
            handle_composer_key(
                KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
                &mut composer
            ),
            ComposerKeyOutcome::Navigated
        );
        for _ in 0..3 {
            handle_composer_key(
                KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
                &mut composer,
            );
        }
        handle_composer_key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE),
            &mut composer,
        );
        assert_eq!(composer.as_str(), "hello");
        handle_composer_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut composer,
        );
        handle_composer_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            &mut composer,
        );
        handle_composer_key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            &mut composer,
        );
        handle_composer_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &mut composer,
        );
        assert_eq!(composer.as_str(), "hello\n\n\n");
        assert_eq!(
            handle_composer_key(
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
                &mut composer
            ),
            ComposerKeyOutcome::Unhandled
        );
        assert_eq!(
            handle_composer_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
                &mut composer
            ),
            ComposerKeyOutcome::Unhandled,
            "Ctrl-Enter intentionally follows the normal send path"
        );
    }

    #[test]
    fn scroll_mode_keeps_home_and_end_transcript_navigation() {
        let mut scroll = TranscriptScroll::default();
        assert!(handle_scroll_boundary_key(KeyCode::Home, &mut scroll));
        assert_eq!(scroll.bottom_offset(), usize::MAX);
        assert!(handle_scroll_boundary_key(KeyCode::End, &mut scroll));
        assert_eq!(scroll.bottom_offset(), 0);
    }

    #[test]
    fn multiline_history_navigation_preserves_original_draft() {
        let mut history = ComposerHistory::new(4);
        history.record("older");
        history.record("top\nbottom");
        let mut composer = Composer::default();
        composer.replace("draft".to_string());

        assert!(handle_vertical_composer_key(
            KeyCode::Up,
            &mut composer,
            &mut history
        ));
        assert_eq!(composer.as_str(), "top\nbottom");
        assert!(handle_vertical_composer_key(
            KeyCode::Up,
            &mut composer,
            &mut history
        ));
        assert_eq!(&composer.as_str()[..composer.cursor()], "top");
        assert!(handle_vertical_composer_key(
            KeyCode::Up,
            &mut composer,
            &mut history
        ));
        assert_eq!(composer.as_str(), "older");
        assert!(handle_vertical_composer_key(
            KeyCode::Down,
            &mut composer,
            &mut history
        ));
        assert_eq!(composer.as_str(), "top\nbottom");
        assert!(handle_vertical_composer_key(
            KeyCode::Down,
            &mut composer,
            &mut history
        ));
        assert_eq!(composer.as_str(), "draft");
    }

    #[test]
    fn cancelled_and_idle_turns_accept_new_prompts() {
        assert!(is_quiescent(TurnStatus::Idle));
        assert!(is_quiescent(TurnStatus::Cancelled));
        assert!(!is_quiescent(TurnStatus::Running));
        assert!(!is_quiescent(TurnStatus::WaitingForApproval));
        assert!(!is_quiescent(TurnStatus::Cancelling));
    }
}
