use super::*;

pub(super) struct FullscreenLayout {
    pub(super) sections: Vec<Rect>,
    editor: EditorLayout,
    pub(super) divider_index: Option<usize>,
    pub(super) tail_index: Option<usize>,
    pub(super) input_index: usize,
    pub(super) hints_index: Option<usize>,
    pub(super) status_index: Option<usize>,
}

pub(super) fn permission_lines(
    prompt: &str,
    selected: usize,
    width: usize,
) -> (bool, Vec<Line<'static>>) {
    let width = width.max(1);
    let option_width = PERMISSION_OPTIONS
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let label = if index == selected {
                format!(" [{label}] ")
            } else {
                format!("  {label}  ")
            };
            UnicodeWidthStr::width(label.as_str())
        })
        .sum::<usize>();
    let horizontal_width = UnicodeWidthStr::width(prompt) + 2 + option_width;
    if horizontal_width <= width {
        let mut spans = vec![
            Span::styled(prompt.to_owned(), theme::tool()),
            Span::raw("  "),
        ];
        spans.extend(PERMISSION_OPTIONS.iter().enumerate().map(|(index, label)| {
            let label = if index == selected {
                format!(" [{label}] ")
            } else {
                format!("  {label}  ")
            };
            let style = if index == selected {
                Style::default().fg(Color::Black).bg(Color::Cyan)
            } else {
                theme::muted()
            };
            Span::styled(label, style)
        }));
        return (false, vec![Line::from(spans)]);
    }

    let mut lines = wrap_styled(prompt, width, theme::tool());
    for (index, label) in PERMISSION_OPTIONS.iter().enumerate() {
        let selected = index == selected;
        let marker = if selected { "> " } else { "  " };
        let style = if selected {
            Style::default().fg(Color::Black).bg(Color::Cyan)
        } else {
            theme::muted()
        };
        let option_lines = wrap_styled(label, width.saturating_sub(2).max(1), style);
        for (row, line) in option_lines.into_iter().enumerate() {
            let prefix = if row == 0 { marker } else { "  " };
            let mut spans = vec![Span::styled(prefix.to_owned(), style)];
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
    }
    lines.extend(wrap_styled(
        "↑↓ choose · Enter · y/a/n/v · Esc · Ctrl+C",
        width,
        theme::muted(),
    ));
    (true, lines)
}

pub(super) fn fullscreen_layout(area: Rect, app: &App) -> FullscreenLayout {
    let editor = layout_editor(&app.input, app.cursor, area.width as usize);
    let permission = app
        .permission_prompt
        .as_ref()
        .map(|prompt| permission_lines(prompt, app.permission_choice, area.width as usize));
    let permission_vertical = permission.as_ref().is_some_and(|(vertical, _)| *vertical);
    let permission_rows = permission
        .as_ref()
        .map(|(_, lines)| lines.len())
        .unwrap_or(1);
    let mut input_height = composer_height(area.height as usize, editor.rows.len());
    if permission_vertical {
        input_height = input_height.min(
            (area.height as usize)
                .saturating_sub(permission_rows)
                .max(1),
        );
    }
    let mut constraints = vec![Constraint::Min(1)];
    let mut next = 1;
    let has_permission = permission.is_some();
    let divider_index = if !permission_vertical && area.height >= 3 {
        let index = next;
        constraints.push(Constraint::Length(1));
        next += 1;
        Some(index)
    } else {
        None
    };
    let tail_index = if has_permission || area.height >= 4 {
        let index = next;
        constraints.push(Constraint::Length(if permission_vertical {
            permission_rows.min(area.height.saturating_sub(1) as usize) as u16
        } else {
            1
        }));
        next += 1;
        Some(index)
    } else {
        None
    };
    let input_index = next;
    constraints.push(Constraint::Length(input_height as u16));
    next += 1;
    let hints_index = if !permission_vertical && area.height as usize > next {
        let index = next;
        constraints.push(Constraint::Length(1));
        next += 1;
        Some(index)
    } else {
        None
    };
    let status_index = if !permission_vertical && area.height as usize > next {
        let index = next;
        constraints.push(Constraint::Length(1));
        Some(index)
    } else {
        None
    };
    FullscreenLayout {
        sections: Layout::vertical(constraints).split(area).to_vec(),
        editor,
        divider_index,
        tail_index,
        input_index,
        hints_index,
        status_index,
    }
}

/// Draws the bottom viewport: streaming tail, completion hint, input row,
/// status line.
pub(super) fn draw(
    terminal: &mut DefaultTerminal,
    app: &App,
    transcript: &Transcript,
) -> io::Result<()> {
    let size = terminal.size().ok();
    let area = size
        .map(|size| Rect::new(0, 0, size.width, size.height))
        .unwrap_or(Rect::new(0, 0, 80, 24));
    LAST_WIDTH.store(area.width as usize, std::sync::atomic::Ordering::Relaxed);
    LAST_PANE_ROWS.store(
        fullscreen_layout(area, app).sections[0].height as usize,
        std::sync::atomic::Ordering::Relaxed,
    );
    // Fence the frame in a synchronized-update pair (CSI ?2026): the
    // terminal applies the whole repaint atomically, so fast frames never
    // tear mid-draw. Terminals without support recover via the spec's
    // timeout. Codex CLI and Claude Code fence the same way.
    io::stdout().sync_update(|_| {
        terminal
            .draw(|frame| render_fullscreen(frame, app, transcript))
            .map(|_| ())
    })?
}

/// Fullscreen layout: scrolling history pane on top, Claude-style divider
/// pinned above the bottom editor block, editor + hints + status at the
/// bottom. The highlight (reverse video) is applied here, at render time.
pub(super) fn render_fullscreen(frame: &mut Frame, app: &App, transcript: &Transcript) {
    let area = frame.area();
    let layout = fullscreen_layout(area, app);
    let sections = &layout.sections;

    let offset = render_history(frame, app, transcript, sections[0]);
    render_tail(frame, app, &layout, offset);
    render_editor(frame, app, &layout);
    render_footer(frame, app, transcript, &layout);
}

fn render_history(frame: &mut Frame, app: &App, transcript: &Transcript, pane: Rect) -> usize {
    let visible_rows = pane.height as usize;
    let rows = wrapped_rows(transcript, pane.width as usize);
    let rows: Vec<_> = if app.scroll_pinned {
        // The tail only uses the offset up to one pane above the visible rows.
        let mut tail: Vec<_> = rows.rev().take(2 * visible_rows).collect();
        tail.reverse();
        tail
    } else {
        rows.collect()
    };
    let offset = first_visible_row(app, &rows, visible_rows);
    let lines: Vec<Line> = rows
        .into_iter()
        .skip(offset)
        .take(visible_rows)
        .map(|display_row| {
            let highlighted = app.highlighted == Some(display_row.block_index);
            let hit_ranges = app
                .search
                .as_ref()
                .map(|search| display_hit_ranges(transcript, &display_row, &search.query))
                .unwrap_or_default();
            let mut row = display_row.line;
            if !hit_ranges.is_empty() {
                // Rebuild spans, splitting any span text at match boundaries
                // so the hit substring gets the highlight style.
                let plain: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
                let mut spans: Vec<Span> = Vec::new();
                let mut consumed = 0usize;
                for (start, end) in &hit_ranges {
                    if *start > consumed {
                        push_plain_spans(&mut spans, &plain[consumed..*start], &row);
                    }
                    push_plain_spans(&mut spans, &plain[*start..*end], &row);
                    let last = spans.last_mut().expect("pushed above");
                    last.style = last
                        .style
                        .add_modifier(ratatui::style::Modifier::BOLD)
                        .fg(Color::Black)
                        .bg(Color::Yellow);
                    consumed = *end;
                }
                push_plain_spans(&mut spans, &plain[consumed..], &row);
                row.spans = spans;
            }
            if highlighted {
                row.style = row.style.add_modifier(Modifier::REVERSED);
            }
            row
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), pane);

    offset
}

fn render_tail(frame: &mut Frame, app: &App, layout: &FullscreenLayout, offset: usize) {
    let sections = &layout.sections;
    let divider_index = layout.divider_index;
    let tail_index = layout.tail_index;
    // ---- divider ----
    if let Some(divider_index) = divider_index {
        let divider = "\u{2500}".repeat(sections[divider_index].width as usize);
        frame.render_widget(
            Paragraph::new(Line::styled(divider, theme::muted())),
            sections[divider_index],
        );
    }

    // ---- row: streaming tail / completion / permission prompt ----
    if let Some(tail_index) = tail_index
        && let Some(prompt) = &app.permission_prompt
    {
        let (_, lines) = permission_lines(
            prompt,
            app.permission_choice,
            sections[tail_index].width as usize,
        );
        frame.render_widget(Paragraph::new(lines), sections[tail_index]);
    } else if let Some(tail_index) = tail_index
        && let Some(completion) = &app.completion
    {
        let candidates = completion_spans(completion, sections[tail_index].width as usize);
        frame.render_widget(Paragraph::new(Line::from(candidates)), sections[tail_index]);
    } else if let Some(tail_index) = tail_index
        && app.busy
        && !app.live.is_empty()
    {
        // Assistant text streams here; thinking streams inside the
        // history pane below.
        let tail = live_tail(&app.live, sections[tail_index].width as usize);
        frame.render_widget(
            Paragraph::new(Line::styled(tail, theme::base())),
            sections[tail_index],
        );
    }

    // Streaming thinking grows inside the history pane: its tail renders
    // as the pane's bottom rows, dim, before being folded into a summary
    // block on flush.
    if app.busy && !app.live_reasoning.is_empty() {
        let width = sections[0].width.max(1) as usize;
        let pane_rows = sections[0].height as usize;
        let tail: String = {
            let budget = width
                .saturating_mul(pane_rows.saturating_sub(offset))
                .max(width);
            app.live_reasoning
                .chars()
                .rev()
                .take(budget * 2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        };
        let wrapped: Vec<Line> = wrap_styled(&tail, width, theme::muted())
            .into_iter()
            .take(pane_rows.saturating_sub(offset))
            .collect();
        let pane = sections[0];
        let tail_rows = wrapped.len() as u16;
        let tail_area = ratatui::layout::Rect {
            x: pane.x,
            y: pane.y + pane.height.saturating_sub(tail_rows),
            width: pane.width,
            height: tail_rows,
        };
        frame.render_widget(ratatui::widgets::Clear, tail_area);
        frame.render_widget(Paragraph::new(wrapped), tail_area);
    }
}

fn render_editor(frame: &mut Frame, app: &App, layout: &FullscreenLayout) {
    let area = frame.area();
    let editor = &layout.editor;
    let input_area = layout.sections[layout.input_index];
    let editor_start = if input_area.height == 0 {
        0
    } else {
        editor
            .cursor_row
            .saturating_add(1)
            .saturating_sub(input_area.height as usize)
    };
    let editor_end = (editor_start + input_area.height as usize).min(editor.rows.len());
    let editor_lines = editor.rows[editor_start..editor_end]
        .iter()
        .map(|row| {
            if let Some(content) = row.strip_prefix("❯ ") {
                Line::from(vec![
                    Span::styled("❯ ".to_owned(), theme::user()),
                    Span::raw(content.to_owned()),
                ])
            } else if let Some(content) = row.strip_prefix('❯') {
                Line::from(vec![
                    Span::styled("❯".to_owned(), theme::user()),
                    Span::raw(content.to_owned()),
                ])
            } else {
                let content = row
                    .strip_prefix("  ")
                    .or_else(|| row.strip_prefix(' '))
                    .unwrap_or(row);
                Line::from(vec![
                    Span::styled(row[..row.len() - content.len()].to_owned(), theme::user()),
                    Span::raw(content.to_owned()),
                ])
            }
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(editor_lines), input_area);
    let cursor_x = (input_area.x as usize + editor.cursor_column)
        .min(area.width.saturating_sub(1) as usize) as u16;
    if input_area.height > 0 && app.permission_prompt.is_none() {
        let cursor_y = input_area.y + (editor.cursor_row - editor_start) as u16;
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn render_footer(frame: &mut Frame, app: &App, transcript: &Transcript, layout: &FullscreenLayout) {
    let sections = &layout.sections;
    let hints_index = layout.hints_index;
    let status_index = layout.status_index;
    // ---- hints row ----
    if let Some(hints_index) = hints_index {
        let width = sections[hints_index].width;
        let hints = if app.permission_prompt.is_some() {
            if width < 100 {
                " ↑↓ choose · Enter confirm · Esc deny · Ctrl+C cancel"
            } else {
                " ↑↓ choose · Enter confirm · y once · a session · n deny · v deny session · Esc deny · Ctrl+C cancel"
            }
        } else if app.completion.is_some() {
            " ↑↓ choose · Tab/Enter accept · Esc close"
        } else if app.resume_pick {
            " Enter a number or id prefix to resume · Esc cancel"
        } else if app.search.is_some() {
            " F3 next · Shift+F3 previous · Esc close"
        } else if app.highlighted.is_some() && !app.busy {
            " ↑↓ block · Enter/c copy · Ctrl+End latest · Esc close"
        } else if app.busy {
            " Esc/Ctrl+C cancel · type to queue · Ctrl+End latest"
        } else if width < 100 {
            if app.keyboard_enhanced {
                " Enter send · Shift+Enter newline · ↑↓ history · Ctrl+C clear/exit · Ctrl+End latest"
            } else {
                " Enter send · Ctrl+J newline · ↑↓ history · Ctrl+C clear/exit · Ctrl+End latest"
            }
        } else if app.keyboard_enhanced {
            " Enter send · Shift+Enter newline · ↑↓ history · Ctrl+C clear/exit · Ctrl+D delete/exit · Ctrl+A/E line · Ctrl+←/→ word · Ctrl+End latest · /help"
        } else {
            " Enter send · Ctrl+J newline · ↑↓ history · Ctrl+C clear/exit · Ctrl+D delete/exit · Ctrl+A/E line · Ctrl+←/→ word · Ctrl+End latest · /help"
        };
        frame.render_widget(
            Paragraph::new(Line::styled(hints, theme::muted())),
            sections[hints_index],
        );
    }

    // ---- status row ----
    if let Some(status_index) = status_index {
        let new_blocks = app
            .new_output_baseline
            .map(|baseline| transcript.blocks.len().saturating_sub(baseline))
            .unwrap_or(0);
        let new_output = if !app.scroll_pinned && new_blocks > 0 {
            format!(" · ↓ {new_blocks} new")
        } else {
            String::new()
        };
        let search_status = app
            .search
            .as_ref()
            .map(|search| {
                let hits = search_hits(transcript, &search.query);
                if hits.is_empty() {
                    " · no matches".to_owned()
                } else {
                    format!(
                        " · {}/{}",
                        search.current.min(hits.len().saturating_sub(1)) + 1,
                        hits.len()
                    )
                }
            })
            .unwrap_or_default();
        let queued_status = if app.queued.is_empty() {
            String::new()
        } else {
            format!(" · {} queued", app.queued.len())
        };
        let verbose_status = if app.verbose { " · verbose" } else { "" };
        let thinking_status = if app.show_thinking {
            ""
        } else {
            " · thinking hidden"
        };
        let status = format!(
            " {}{search_status}{queued_status}{verbose_status}{thinking_status}{new_output}",
            app.status
        );
        frame.render_widget(
            Paragraph::new(Line::styled(status, theme::muted())),
            sections[status_index],
        );
    }
}
