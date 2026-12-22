use super::*;

/// The write-checkpoint for a finished call, for diff rendering.
fn checkpoint_for(
    journal: &std::sync::Arc<std::sync::Mutex<checkpoint::WriteJournal>>,
    call_id: &str,
) -> Option<WriteCheckpoint> {
    let journal = journal.lock().expect("write journal lock poisoned");
    journal.latest_for_call(call_id)
}

fn apply_update(
    update: UiEvent,
    app: &mut App,
    transcript: &mut Transcript,
    write_journal: &Arc<std::sync::Mutex<checkpoint::WriteJournal>>,
) {
    match update {
        UiEvent::Text(text) => {
            flush_reasoning(transcript, app);
            app.live.push_str(&text);
            // Completed lines go straight to the scrollback,
            // except while a code fence is open: those lines
            // hold back until the fence closes, so a half-
            // streamed block never renders as broken text.
            loop {
                let end = committable_prefix(&app.live);
                let Some(newline) = app.live[..end].find('\n') else {
                    break;
                };
                let line: String = app.live.drain(..newline + 1).collect();
                print_text(transcript, line.trim_end_matches('\n'));
            }
        }
        UiEvent::Reasoning(text) => {
            if app.show_thinking {
                flush_live(transcript, app);
                app.live_reasoning.push_str(&text);
            }
        }
        UiEvent::ToolStart { name, summary } => {
            flush_reasoning(transcript, app);
            flush_live(transcript, app);
            let line = if summary.is_empty() {
                format!("⏺ {name}")
            } else {
                format!("⏺ {name} · {summary}")
            };
            print_tool(transcript, &line);
            app.running_tool = Some(transcript.blocks.len() - 1);
        }
        UiEvent::ToolDone {
            call_id,
            name,
            is_error,
            result,
        } => {
            flush_reasoning(transcript, app);
            flush_live(transcript, app);
            // Flip the running ⏺ line in place to ✓/✗ when it
            // is still a single recorded row; otherwise print
            // the status as its own row.
            let status_line = if is_error {
                Line::styled(format!("✗ {name}"), theme::removed())
            } else {
                Line::styled(format!("✓ {name}"), theme::tool_ok())
            };
            let mut printed_status = false;
            if let Some(block) = app.running_tool.take()
                && flip_tool_line(transcript, block, status_line.clone())
            {
                printed_status = true;
            }
            let checkpoint = checkpoint_for(write_journal, &call_id);
            if is_error {
                if !printed_status {
                    transcript.push_block(vec![status_line]);
                }
            } else if let Some(checkpoint) = &checkpoint {
                let max_lines = if app.verbose {
                    usize::MAX
                } else {
                    DIFF_FOLD_LINES
                };
                for movement in &checkpoint.movements {
                    transcript.push_block(movement_diff_lines(movement, max_lines));
                }
            } else if !printed_status {
                // No file movement to show: a quiet result line
                // confirms the call landed.
                print_artifact(transcript, &format!("  ✓ {name}"));
            }
            // Result preview under the status line, unless the
            // result is trivial or a diff already told the story.
            let already_shown = checkpoint.is_some();
            let preview = result.trim();
            if !preview.is_empty()
                && !already_shown
                && preview != "ok"
                && !preview.starts_with("wrote ")
            {
                let max_chars = if app.verbose { 8_000 } else { 400 };
                let mut excerpt: String = preview.chars().take(max_chars).collect();
                if preview.chars().count() > max_chars {
                    let total_lines = preview.lines().count();
                    excerpt.push_str(&format!(
                        "\n  … truncated, {total_lines} lines total (Ctrl+O verbose)"
                    ));
                }
                print_block(transcript, &format!("  {excerpt}"), theme::muted());
            }
        }
    }
}

fn show_permission(app: &mut App, transcript: &mut Transcript, request: &PermissionRequest) {
    flush_reasoning(transcript, app);
    flush_live(transcript, app);
    let details = permission_details(&request.call.name, &request.call.arguments);
    if app.running_tool.is_none() {
        // The observer's ⏺ line already announced this call;
        // only print one when there is none to flip later.
        print_tool(
            transcript,
            &format!(
                "⏺ {} · {}",
                request.call.name,
                tool_summary(&request.call.name, &request.call.arguments)
            ),
        );
        app.running_tool = Some(transcript.blocks.len() - 1);
    }
    if !details.is_empty() {
        print_dim(transcript, &details);
    }
    app.status = "Waiting for permission".to_owned();
    app.permission_choice = 0;
    app.permission_prompt = Some(format!("Permission for {}", request.call.name));
    app.permission_shown_at = Some(std::time::Instant::now());
}

fn handle_input(
    key: InputEvent,
    app: &mut App,
    transcript: &mut Transcript,
    pending: &mut Option<PermissionRequest>,
    cancellation: &RunCancellation,
) {
    if let InputEvent::Mouse(mouse) = key {
        // The wheel works mid-run too: reading back while the
        // model streams is the main use of manual scrolling.
        use crossterm::event::MouseEventKind;
        if let MouseEventKind::ScrollUp | MouseEventKind::ScrollDown = mouse.kind {
            let pane_rows = LAST_PANE_ROWS
                .load(std::sync::atomic::Ordering::Relaxed)
                .max(1);
            let delta = if mouse.kind == MouseEventKind::ScrollUp {
                -3
            } else {
                3
            };
            scroll_by(app, transcript, pane_rows, delta);
        }

        return;
    }
    if pending.is_some() {
        if let InputEvent::Key(key) = key
            && key.kind == KeyEventKind::Press
        {
            let armed = app
                .permission_shown_at
                .is_none_or(|shown| shown.elapsed() >= PERMISSION_ARM_DELAY);
            let decision = match key.code {
                KeyCode::PageUp | KeyCode::PageDown => {
                    let pane_rows = LAST_PANE_ROWS
                        .load(std::sync::atomic::Ordering::Relaxed)
                        .max(1);
                    let page_delta = (pane_rows as isize - 1).max(1);
                    let delta = if key.code == KeyCode::PageUp {
                        -page_delta
                    } else {
                        page_delta
                    };
                    scroll_by(app, transcript, pane_rows, delta);
                    None
                }
                KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.scroll_pinned = true;
                    app.scroll_anchor = None;
                    app.new_output_baseline = None;
                    None
                }
                KeyCode::Up => {
                    app.permission_choice = (app.permission_choice + PERMISSION_OPTIONS.len() - 1)
                        % PERMISSION_OPTIONS.len();
                    None
                }
                KeyCode::Down => {
                    app.permission_choice = (app.permission_choice + 1) % PERMISSION_OPTIONS.len();
                    None
                }
                KeyCode::Enter if !armed => None,
                KeyCode::Enter => Some(match app.permission_choice {
                    1 => PermissionDecision::allow_for_session(),
                    2 => PermissionDecision::deny_once(),
                    3 => PermissionDecision {
                        outcome: ToolPermissionOutcome::Denied,
                        scope: ToolPermissionScope::Session,
                        source: ToolPermissionSource::User,
                    },
                    _ => PermissionDecision::allow_once(),
                }),
                // Esc only denies, so it stays live while unarmed.
                KeyCode::Esc => permission_decision(key),
                _ if !armed => None,
                _ => permission_decision(key),
            };
            if let Some(decision) = decision {
                let _ = pending
                    .take()
                    .expect("permission pending")
                    .reply
                    .send(decision);
                app.permission_prompt = None;
                app.permission_shown_at = None;
                app.permission_choice = 0;
                app.status = "Working".to_owned();
            } else if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
                let _ = pending
                    .take()
                    .expect("permission pending")
                    .reply
                    .send(PermissionDecision::deny_once());
                app.permission_prompt = None;
                app.permission_shown_at = None;
                app.permission_choice = 0;
                cancellation.cancel();
                app.status = "Cancelling".to_owned();
            }
        }
    } else if let InputEvent::Key(key) = key {
        if key.kind == KeyEventKind::Press && app.search.is_some() && key.code == KeyCode::F(3) {
            app.step_search(transcript, !key.modifiers.contains(KeyModifiers::SHIFT));
        } else if key.kind == KeyEventKind::Press
            && key.code == KeyCode::End
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            app.scroll_pinned = true;
            app.scroll_anchor = None;
            app.new_output_baseline = None;
            app.highlighted = None;
        } else if key.kind == KeyEventKind::Press && key.code == KeyCode::Esc {
            if !dismiss_temporary_state(app) {
                cancellation.cancel();
                app.status = "Cancelling".to_owned();
            }
        } else if key.kind == KeyEventKind::Press
            && key.code == KeyCode::Char('c')
            && key.modifiers == KeyModifiers::CONTROL
        {
            cancellation.cancel();
            app.status = "Cancelling".to_owned();
        } else if key.kind == KeyEventKind::Press
            && app.completion.is_none()
            && (matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                || (matches!(key.code, KeyCode::Up | KeyCode::Down)
                    && !editor_has_multiple_visual_rows(
                        &app.input,
                        app.cursor,
                        LAST_WIDTH.load(std::sync::atomic::Ordering::Relaxed).max(1),
                    )))
        {
            // While a run is in flight the editor has nothing to
            // do with these keys: they scroll the history pane
            // and navigate blocks, exactly as when idle.
            match key.code {
                KeyCode::Up => navigate_blocks(transcript, app, true),
                KeyCode::Down => navigate_blocks(transcript, app, false),
                KeyCode::PageUp | KeyCode::PageDown => {
                    let pane_rows = LAST_PANE_ROWS
                        .load(std::sync::atomic::Ordering::Relaxed)
                        .max(1);
                    let page_delta = (pane_rows as isize - 1).max(1);
                    let delta = if key.code == KeyCode::PageUp {
                        -page_delta
                    } else {
                        page_delta
                    };
                    scroll_by(app, transcript, pane_rows, delta);
                }
                _ => {}
            }
        } else {
            match handle_editor(app, InputEvent::Key(key)) {
                EditorAction::Submit(text) => {
                    app.queued.push_back(text);
                    app.scroll_pinned = true;
                    app.scroll_anchor = None;
                    app.new_output_baseline = None;
                    app.highlighted = None;
                }
                EditorAction::None => {}
                EditorAction::Exit => {}
            }
        }
    }
}

pub(super) async fn run_turn(
    session: &mut InteractiveSession,
    app: &mut App,
    terminal: &mut DefaultTerminal,
    transcript: &mut Transcript,
    keys: &mut tokio::sync::mpsc::UnboundedReceiver<io::Result<InputEvent>>,
    text: String,
) -> Result<(), Box<dyn std::error::Error>> {
    app.busy = true;
    app.status = "Working".to_owned();
    app.refresh_completion();
    print_user(transcript, &text);
    draw(terminal, app, transcript)?;

    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel();
    let tui_observer = TuiObserver::new(ui_tx);
    interactive::set_progress(
        session.manager.runtime_mut().model_mut(),
        tui_observer.sink(),
    );
    let mut observers: Vec<Arc<dyn SessionEventObserver>> = vec![
        Arc::clone(&session.store) as Arc<dyn SessionEventObserver>,
        Arc::clone(&tui_observer) as Arc<dyn SessionEventObserver>,
    ];
    crate::evaluation::attach(&mut observers, &session.arabica_home);
    let observer: Arc<dyn SessionEventObserver> = Arc::new(FanOutObserver::new(observers));
    let cancellation = RunCancellation::new();
    let (permission_tx, mut permission_rx) =
        tokio::sync::mpsc::unbounded_channel::<PermissionRequest>();
    let control = DispatchControl {
        run: RunControl {
            cancellation: Some(cancellation.clone()),
            permissions: Some(ToolPermissionGate {
                policy: interactive::policy(),
                approver: Some(permission_tx),
            }),
        },
        observer: Some(observer),
    };
    let envelope = CommandEnvelope::new(
        CommandId::new(uuid::Uuid::now_v7().to_string()),
        Some(session.session_id.clone()),
        Command::MessageSend {
            images: Vec::new(),
            content: text,
        },
    );
    // Taken before dispatch's mutable borrow of the session: the loop
    // below reads write checkpoints while the run is in flight.
    let write_journal = session.manager.runtime().runner().write_journal();
    let dispatch = session.manager.dispatch(envelope, control);
    tokio::pin!(dispatch);
    let mut pending: Option<PermissionRequest> = None;
    let result = loop {
        tokio::select! {
            result = &mut dispatch => break result,
            Some(update) = ui_rx.recv() => {
                apply_update(update, app, transcript, &write_journal);
                draw(terminal, app, transcript)?;
            }
            Some(request) = permission_rx.recv(), if pending.is_none() => {
                show_permission(app, transcript, &request);
                pending = Some(request);
                draw(terminal, app, transcript)?;
            }
            Some(key) = keys.recv() => {
                handle_input(key?, app, transcript, &mut pending, &cancellation);
                draw(terminal, app, transcript)?;
            }
        }
    };
    while let Ok(update) = ui_rx.try_recv() {
        apply_update(update, app, transcript, &write_journal);
    }
    flush_reasoning(transcript, app);
    flush_live(transcript, app);
    app.busy = false;
    app.permission_cleanup();
    match result {
        Ok(events) => {
            app.status = "Ready".to_owned();
            for event in events {
                match event.event {
                    Event::RunFailed { message } => {
                        app.status = "Failed".to_owned();
                        print_error(transcript, &format!("✗ {message}"));
                    }
                    Event::RunCancelled => {
                        app.status = "Cancelled".to_owned();
                        print_dim(transcript, "run cancelled");
                    }
                    _ => {}
                }
            }
        }
        Err(error) => {
            app.status = "Failed".to_owned();
            print_error(transcript, &error.to_string());
        }
    }
    draw(terminal, app, transcript)?;
    Ok(())
}
