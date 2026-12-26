//! Complete Ratatui frame renderer for `TuiApp`, operational across tiny
//! (`20x10`), compact (`80x24`), and wide (`140x40`) viewports with zero
//! overlapping modals.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::Span,
    widgets::{Block, Borders, Clear, Widget},
};
use vesicle_i18n::{MessageKey, t_for};

use crate::{
    chat_view::{
        artifact_focus_preview_height, render_artifact_focus_preview, render_empty_hero,
        render_footer, render_header, render_sidebar, render_splash, should_show_empty_hero,
    },
    commands::{render_argument_menu, render_command_menu},
    composer::{ComposerRenderOptions, adaptive_composer_height, render_composer},
    layout::{LayoutInput, LayoutMetrics, compute_areas},
    panels::{
        BottomSurfaceKind, BottomSurfaceRenderContext, ShellPage, pending_decision_strip,
        render_bottom_surface, render_pending_decision_strip,
    },
    queue::{busy_composer_placeholder, render_queue_preview},
    reading::{expanded_reading_area, render_reading_view},
    side_question::{SideQuestionOverlayView, render_side_question_overlay},
    transcript::{TranscriptBody, TranscriptRenderOptions, build_transcript_lines},
    workspace::{EditorStatusTone, WorkspaceRenderOptions, render_workspace_page},
    workspace_ops::{
        StatusTone, render_dirty_gate_bar, render_file_op_bar, render_validation_panel,
    },
};

use super::state::TuiApp;

/// Result of rendering one complete `TuiApp` frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TuiFrameRenderResult {
    pub cursor: Option<(u16, u16)>,
}

impl TuiApp {
    /// Render the entire interactive shell into `buf` within `area`.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> TuiFrameRenderResult {
        self.last_area = area;
        if area.width == 0 || area.height == 0 {
            return TuiFrameRenderResult::default();
        }

        let palette = self.palette();
        let locale = self.config.locale;

        // Paint base background cleanly across the full viewport.
        for y in area.y..area.y.saturating_add(area.height) {
            for x in area.x..area.x.saturating_add(area.width) {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_char(' ');
                    cell.set_bg(palette.bg);
                }
            }
        }

        let surface_kind = self.bottom_surface.resolve_for_page(self.page).kind();
        let has_pending_strip = pending_decision_strip(
            &self.bottom_surface,
            self.page,
            usize::from(area.width),
            locale,
        )
        .is_some();

        let mut layout_input = LayoutInput::new(area.width, area.height);
        layout_input.has_gate = surface_kind.is_decision_panel()
            || matches!(
                surface_kind,
                BottomSurfaceKind::Yolo
                    | BottomSurfaceKind::SessionMigration
                    | BottomSurfaceKind::QualityRewriteConfirm
            );
        layout_input.has_picker = surface_kind.is_picker();
        layout_input.has_pending_strip = has_pending_strip;

        let mut metrics = LayoutMetrics::resolve(layout_input);

        // Adapt bottom height for multiline composer drafts when composer owns the bottom.
        if surface_kind == BottomSurfaceKind::Composer {
            let inner_w = usize::from(area.width.saturating_sub(2)).max(8);
            let adaptive = adaptive_composer_height(&self.composer.value, inner_w, 1, 6);
            let max_bottom = area
                .height
                .saturating_sub(
                    metrics.header_height
                        + metrics.footer_height
                        + metrics.pending_strip_height
                        + 4,
                )
                .max(3);
            let desired = adaptive
                .min(max_bottom)
                .min(area.height.saturating_sub(metrics.header_height));
            if desired != metrics.bottom_height {
                let remaining = area
                    .height
                    .saturating_sub(metrics.header_height + desired + metrics.footer_height);
                metrics.bottom_height = desired;
                metrics.pending_strip_height = u16::from(has_pending_strip && remaining > 1);
                metrics.body_height = remaining.saturating_sub(metrics.pending_strip_height);
            }
        }

        let areas = compute_areas(area, &metrics);

        // Sync transient Alt+A visibility with live sidebar state.
        self.artifact_focus.sync_visibility(
            self.page == ShellPage::Chat && metrics.show_sidebar,
            &self.sidebar.artifacts,
        );

        // 1. Header bar.
        render_header(&self.header, areas.header, buf, palette);

        // 2. Expanded reading overlay owns the entire header-to-footer band.
        if self.reader.is_expanded() {
            let reading_area =
                expanded_reading_area(area, metrics.header_height, metrics.footer_height);
            render_reading_view(reading_area, buf, &self.reader, palette, locale);
            self.render_footer_bar(areas.footer, buf, metrics.show_sidebar);
            if self.splash.is_visible() {
                render_splash(&self.splash, area, buf, palette);
            }
            return TuiFrameRenderResult::default();
        }

        let mut cursor = None;

        // 3. Main body: Chat page OR Workspace page.
        if self.page == ShellPage::Workspace {
            let body_area = Rect::new(area.x, areas.main_stream.y, area.width, metrics.body_height);
            cursor = self.render_workspace_body(body_area, buf);
        } else {
            self.render_chat_body(area, &areas, metrics.show_sidebar, buf);
        }

        // 4. Optional Workspace one-line pending-decision strip (paid from body budget).
        if let Some(strip_area) = areas.pending_strip {
            render_pending_decision_strip(
                strip_area,
                buf,
                &self.bottom_surface,
                self.page,
                palette,
                locale,
            );
        }

        // 5. BottomSurface modal/picker OR shared Composer.
        let bottom_rendered = render_bottom_surface(
            areas.bottom_surface,
            buf,
            &self.bottom_surface,
            &BottomSurfaceRenderContext {
                page: self.page,
                zone: self.reader.prompt_zone(),
                reading_available: self.reader.is_available(),
                registry: self.provider_registry.as_deref(),
                palette,
            },
        );

        if !bottom_rendered {
            let composer_focused = !self.splash.is_visible()
                && !self.side_question.is_open()
                && !self.artifact_focus.is_active()
                && (self.page == ShellPage::Chat
                    || self.workspace.focus_region()
                        == crate::workspace::WorkspaceFocusRegion::Composer);
            let default_placeholder = if self.busy {
                busy_composer_placeholder(self.queue.len()).to_owned()
            } else {
                t_for(locale, MessageKey::TuiComposerPlaceholder, &[])
            };
            let comp_cursor = render_composer(
                &self.composer,
                areas.bottom_surface,
                buf,
                ComposerRenderOptions {
                    placeholder: &default_placeholder,
                    focused: composer_focused,
                    busy: self.busy,
                    queued_count: self.queue.len(),
                    locale,
                    palette,
                },
            );
            if composer_focused {
                cursor = comp_cursor;
            }
        }

        // 6. Optional completion popup or FIFO queue preview (never overlaps modals).
        if surface_kind == BottomSurfaceKind::Composer
            && !self.side_question.is_open()
            && metrics.body_height >= 4
        {
            let popup_host = if self.page == ShellPage::Workspace {
                Rect::new(area.x, areas.main_stream.y, area.width, metrics.body_height)
            } else {
                areas.main_stream
            };
            self.render_composer_popups(popup_host, buf);
        }

        // 7. Optional `/btw` side-question visual overlay over the Chat body.
        if self.side_question.is_open() && areas.main_stream.height >= 4 {
            let overlay_area =
                Rect::new(area.x, areas.main_stream.y, area.width, metrics.body_height);
            let overlay_state = self.side_question.overlay().cloned();
            if let Some(ov) = overlay_state {
                let exchanges = self.side_question.session_exchanges(&ov.session_id);
                let exchange = exchanges.get(ov.exchange_index);
                let main_status = self.sidebar.status.clone();
                let view = SideQuestionOverlayView {
                    exchange,
                    index: ov.exchange_index,
                    total: exchanges.len(),
                    scroll_offset: ov.scroll_offset,
                    main_status: &main_status,
                };
                let max_scroll = render_side_question_overlay(overlay_area, buf, &view, palette);
                self.side_question.set_max_scroll(max_scroll);
                cursor = None;
            }
        }

        // 8. Footer bar.
        self.render_footer_bar(areas.footer, buf, metrics.show_sidebar);

        // 9. Optional startup splash overlay (painted last, never blocks input).
        if self.splash.is_visible() {
            render_splash(&self.splash, area, buf, palette);
            cursor = None;
        }

        TuiFrameRenderResult { cursor }
    }

    fn render_chat_body(
        &mut self,
        full_area: Rect,
        areas: &crate::layout::LayoutAreas,
        show_sidebar: bool,
        buf: &mut Buffer,
    ) {
        let palette = self.palette();
        let locale = self.config.locale;
        let mut sidebar_area = areas.sidebar;
        let mut stream_area = areas.main_stream;

        // Optional Alt+A untruncated ArtifactFocusPreview strip.
        if let Some(focused_path) = self.artifact_focus.focused_path()
            && show_sidebar
            && stream_area.height > 4
        {
            let strip_h = artifact_focus_preview_height(focused_path, usize::from(full_area.width))
                .min(stream_area.height.saturating_sub(3));
            if strip_h >= 2 {
                let strip_rect = Rect::new(full_area.x, stream_area.y, full_area.width, strip_h);
                let idx = self
                    .sidebar
                    .artifacts
                    .iter()
                    .position(|a| a.path == focused_path)
                    .unwrap_or(0);
                render_artifact_focus_preview(
                    focused_path,
                    idx,
                    self.sidebar.artifacts.len(),
                    strip_rect,
                    buf,
                    palette,
                );
                stream_area = Rect::new(
                    stream_area.x,
                    stream_area.y.saturating_add(strip_h),
                    stream_area.width,
                    stream_area.height.saturating_sub(strip_h),
                );
                if let Some(side) = sidebar_area {
                    sidebar_area = Some(Rect::new(
                        side.x,
                        side.y.saturating_add(strip_h),
                        side.width,
                        side.height.saturating_sub(strip_h),
                    ));
                }
            }
        }

        if let Some(side_rect) = sidebar_area {
            render_sidebar(
                &self.sidebar,
                self.artifact_focus.focused_path(),
                side_rect,
                buf,
                palette,
            );
        }

        if stream_area.width < 3 || stream_area.height < 2 {
            return;
        }

        let msg_title = t_for(locale, MessageKey::TuiMessagesPanelTitle, &[]);
        let msg_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette.section_border))
            .style(Style::default().bg(palette.bg))
            .title(Span::styled(
                msg_title,
                Style::default().fg(palette.text_secondary),
            ));
        let msg_inner = msg_block.inner(stream_area);
        msg_block.render(stream_area, buf);

        if msg_inner.width == 0 || msg_inner.height == 0 {
            return;
        }

        let show_empty = should_show_empty_hero(
            &self.transcript,
            &self.streaming_reasoning,
            &self.streaming_assistant,
        );
        if show_empty {
            let notices: Vec<&str> = self
                .transcript
                .iter()
                .filter_map(|item| match &item.body {
                    TranscriptBody::System {
                        text,
                        is_compact_summary: false,
                        ..
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            render_empty_hero(&notices, locale, msg_inner, buf, palette);
        } else {
            let focused_ids: Vec<&str> = self.turn_focus.focused_message_ids();
            let lines = build_transcript_lines(
                &self.transcript,
                TranscriptRenderOptions {
                    width: usize::from(msg_inner.width),
                    reasoning_mode: self.sidebar.reasoning_mode,
                    active_engine: Some(&self.header.engine_id),
                    focused_message_ids: &focused_ids,
                    streaming_reasoning: &self.streaming_reasoning,
                    streaming_assistant: &self.streaming_assistant,
                    palette,
                },
            );
            self.viewport.render(&lines, msg_inner, buf, palette);
        }
    }

    fn render_workspace_body(&mut self, body_area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        if body_area.width == 0 || body_area.height == 0 {
            return None;
        }
        let palette = self.palette();
        let locale = self.config.locale;

        // Project path-owned validation summary for the open/selected file.
        let open_path = self.workspace.open_file().map(|f| f.path().to_owned());
        let val_tuple = open_path.as_deref().and_then(|path| {
            let snap = self.validation.snapshot_for(path)?;
            let summary = snap.summary_for(locale);
            let tone = match snap.status_tone() {
                Some(StatusTone::Error) => EditorStatusTone::Error,
                Some(StatusTone::Warn) => EditorStatusTone::Warning,
                Some(StatusTone::Success) => EditorStatusTone::Success,
                Some(StatusTone::Info) | None => EditorStatusTone::Info,
            };
            Some((path.to_owned(), summary, tone))
        });

        let suspended = self.splash.is_visible()
            || self.validation.is_open()
            || self.file_ops.is_modal_active()
            || self.external_editor.dirty_gate().is_some()
            || self.bottom_surface.resolve_for_page(self.page).kind()
                != BottomSurfaceKind::Composer;

        let mut opts = WorkspaceRenderOptions::new(palette);
        opts.input_suspended = suspended;
        if let Some((ref p, ref s, tone)) = val_tuple {
            opts.validation_summary = Some((p.as_str(), s.as_str(), tone));
        }

        let res = render_workspace_page(&self.workspace, body_area, buf, opts);
        if let Some((w, h)) = res.editor_inner_size {
            self.workspace.set_viewport_metrics(w, h);
        }

        // Optional B4 `v` findings panel rendered in lower portion of Workspace body.
        if self.validation.is_open() && body_area.height >= 6 {
            let panel_h = (body_area.height / 2).clamp(5, 12).min(body_area.height);
            let panel_area = Rect::new(
                body_area.x,
                body_area.y.saturating_add(body_area.height - panel_h),
                body_area.width,
                panel_h,
            );
            let can_jump = self
                .validation
                .can_jump(open_path.as_deref(), self.workspace.can_edit_open_file());
            render_validation_panel(panel_area, buf, &self.validation, can_jump, palette, locale);
        }

        // B4 file-op bar/dialog or B5 dirty-gate bar overlays the Workspace bottom status row.
        let status_row = Rect::new(
            body_area.x,
            body_area
                .y
                .saturating_add(body_area.height.saturating_sub(1)),
            body_area.width,
            1,
        );
        if let Some(prompt) = self.external_editor.dirty_gate() {
            render_dirty_gate_bar(status_row, buf, prompt, palette);
        } else if self.file_ops.is_modal_active() {
            render_file_op_bar(status_row, buf, &self.file_ops, palette);
        }

        res.cursor
    }

    fn render_composer_popups(&self, main_stream: Rect, buf: &mut Buffer) {
        let palette = self.palette();

        if self.completion.command_menu_open() && !self.completion.command_menu_items().is_empty() {
            let items = self.completion.command_menu_items();
            let h = (items.len() as u16)
                .min(6)
                .min(main_stream.height.saturating_sub(1));
            if h > 0 {
                let popup = Rect::new(
                    main_stream.x,
                    main_stream.y.saturating_add(main_stream.height - h),
                    main_stream.width,
                    h,
                );
                Clear.render(popup, buf);
                render_command_menu(
                    popup,
                    buf,
                    items,
                    self.completion.command_menu_selected(),
                    palette,
                    Some(usize::from(h)),
                );
            }
            return;
        }

        if self.completion.argument_menu_open() {
            let items = self.completion.argument_items();
            let hint = self
                .completion
                .argument_draft()
                .map(|d| d.hint.as_str())
                .filter(|h| !h.is_empty());
            let desired = (items.len() as u16 + 1).clamp(1, 6);
            let h = desired.min(main_stream.height.saturating_sub(1));
            if h > 0 {
                let popup = Rect::new(
                    main_stream.x,
                    main_stream.y.saturating_add(main_stream.height - h),
                    main_stream.width,
                    h,
                );
                Clear.render(popup, buf);
                render_argument_menu(
                    popup,
                    buf,
                    items,
                    self.completion.argument_selected(),
                    hint,
                    palette,
                    Some(usize::from(h.saturating_sub(1)).max(1)),
                );
            }
            return;
        }

        if !self.queue.is_empty() {
            let h = ((self.queue.len() + 1) as u16)
                .min(4)
                .min(main_stream.height.saturating_sub(1));
            if h > 0 {
                let preview = Rect::new(
                    main_stream.x,
                    main_stream.y.saturating_add(main_stream.height - h),
                    main_stream.width,
                    h,
                );
                Clear.render(preview, buf);
                render_queue_preview(preview, buf, self.queue.items(), self.busy, palette);
            }
        }
    }

    fn render_footer_bar(&mut self, area: Rect, buf: &mut Buffer, show_sidebar: bool) {
        let palette = self.palette();
        self.footer.sidebar_visible = self.page == ShellPage::Chat && show_sidebar;
        self.footer.artifact_count = self.sidebar.artifacts.len();
        self.footer.busy = self.busy;
        self.footer.queued_count = self.queue.len();
        render_footer(&self.footer, area, buf, palette);
    }
}
