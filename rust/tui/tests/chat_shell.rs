use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use vesicle_i18n::Locale;
use vesicle_tui::brand::SplashMode;
use vesicle_tui::chat_view::{
    ActivePage, ArtifactFocusKeyResult, ArtifactFocusState, ChatPageState, FooterViewState,
    HeaderViewState, SidebarArtifact, SidebarMcpServer, SidebarMcpState, SidebarProcess,
    SidebarViewState, SplashViewState, render_chat_page, render_sidebar,
};
use vesicle_tui::composer::{
    ComposerAction, ComposerAttachment, ComposerHistory, ComposerState, ImagePasteOutcome,
    composer_cursor_coords, layout_composer_text, render_composer_lines,
};
use vesicle_tui::theme::{ThemeMode, ThemePalette};
use vesicle_tui::transcript::{
    AgentCardStatus, AgentCardView, ArtifactCardView, ImageBadge, ProcessPreviewLine,
    ProviderFailureView, ReasoningMode, ReasoningView, StagePacketView, ToolCardView,
    ToolOutcomeSummary, ToolStage, TranscriptBody, TranscriptItem, TranscriptRenderOptions,
    TranscriptRole, TranscriptViewport, UsageSummary, ValidationView, annotate_diff_lines,
    build_transcript_lines, diff_text,
};

fn buffer_text(backend: &TestBackend) -> String {
    let buf = backend.buffer();
    let area = buf.area;
    let mut rows = Vec::with_capacity(usize::from(area.height));
    for y in area.y..area.y + area.height {
        let mut line = String::new();
        let mut x = area.x;
        while x < area.x + area.width {
            let sym = buf[(x, y)].symbol();
            line.push_str(sym);
            let step = vesicle_tui::format::display_width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        rows.push(line.trim_end().to_owned());
    }
    rows.join("\n")
}

fn sample_sidebar() -> SidebarViewState {
    SidebarViewState {
        status: "ready".to_owned(),
        session_path: ".vesicle/sessions/demo.jsonl".to_owned(),
        session_id: Some("sess-1".to_owned()),
        thinking_tier: "high".to_owned(),
        reasoning_mode: ReasoningMode::Collapsed,
        active_skills: vec!["vesicle-docs".to_owned()],
        agents: vec![AgentCardView {
            run_id: "run-1".to_owned(),
            handle: "researcher".to_owned(),
            profile_id: "explorer".to_owned(),
            mode: "background".to_owned(),
            description: "Inspect chapter continuity".to_owned(),
            status: AgentCardStatus::Running,
            delivery: None,
            progress: Some("scanning notes".to_owned()),
            result_preview: None,
            tool_uses: Some(3),
            total_tokens: Some(1800),
            elapsed_ms: Some(4200),
            parent_session_id: Some("sess-1".to_owned()),
        }],
        processes: vec![SidebarProcess {
            task_id: "proc-1".to_owned(),
            running: true,
            parent_session_id: Some("sess-1".to_owned()),
        }],
        mcp: SidebarMcpState {
            loading: false,
            configured: true,
            enabled: true,
            servers: vec![SidebarMcpServer {
                id: "docs".to_owned(),
                enabled: true,
                connected: true,
                tool_count: 4,
                era: Some("2025".to_owned()),
            }],
        },
        artifacts: vec![
            SidebarArtifact {
                path: "workspace/溪因_scenario_want_day_extremely_long_filename.md".to_owned(),
                quality_warning: false,
            },
            SidebarArtifact {
                path: "novels/第一章/开篇草案.md".to_owned(),
                quality_warning: true,
            },
        ],
        selected_artifact_path: None,
        session_usage: Some(UsageSummary {
            input_tokens: 12_000,
            output_tokens: 2_400,
            cached_input_tokens: 8_000,
            context_input_tokens: 12_000,
        }),
        context_window_tokens: 128_000,
    }
}

fn sample_header() -> HeaderViewState {
    HeaderViewState {
        engine_id: "stage".to_owned(),
        provider_id: "openai".to_owned(),
        model_id: "gpt-4o".to_owned(),
        permission_mode: "YOLO".to_owned(),
        dangerously_skip_permissions: false,
        web_search_enabled: true,
        context_used_tokens: 12_000,
        context_window_tokens: 128_000,
        page: ActivePage::Chat,
        workspace_root: None,
        active_agents: 1,
        running_processes: 1,
    }
}

fn sample_footer() -> FooterViewState {
    let usage = UsageSummary {
        input_tokens: 12_000,
        output_tokens: 2_400,
        cached_input_tokens: 8_000,
        context_input_tokens: 12_000,
    };
    FooterViewState {
        provider_id: "openai".to_owned(),
        model_id: "gpt-4o".to_owned(),
        has_api_key: true,
        turn_usage: Some(usage),
        session_usage: Some(usage),
        context_window_tokens: 128_000,
        busy: false,
        queued_count: 0,
        sidebar_visible: true,
        artifact_count: 2,
        locale: Locale::En,
    }
}

#[test]
fn chat_page_renders_cleanly_at_80x24_and_140x40_with_sidebar_and_structured_cards() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let header = sample_header();
    let sidebar = sample_sidebar();
    let footer = sample_footer();
    let composer = ComposerState::with_value("Draft next beat", 15);
    let diff = annotate_diff_lines(diff_text("old line\nkeep", "new line\nkeep"), 10);

    let items = vec![
        TranscriptItem {
            id: "u1".to_owned(),
            role: TranscriptRole::User,
            body: TranscriptBody::User {
                text: "Outline chapter one".to_owned(),
                images: vec![ImageBadge {
                    index: 1,
                    label: "reference.png".to_owned(),
                    bytes: 4096,
                }],
            },
        },
        TranscriptItem {
            id: "t1-call".to_owned(),
            role: TranscriptRole::Tool,
            body: TranscriptBody::Tool(ToolCardView {
                stage: ToolStage::Call,
                name: "replace_in_file".to_owned(),
                target: "novels/ch1.md".to_owned(),
                ok: true,
                hunk_header: Some("@@ -10,2 +10,2 @@".to_owned()),
                diff_lines: diff,
                outcome: None,
                error_summary: None,
                images: Vec::new(),
            }),
        },
        TranscriptItem {
            id: "t1-res".to_owned(),
            role: TranscriptRole::Tool,
            body: TranscriptBody::Tool(ToolCardView {
                stage: ToolStage::Result,
                name: "replace_in_file".to_owned(),
                target: "novels/ch1.md".to_owned(),
                ok: true,
                hunk_header: None,
                diff_lines: Vec::new(),
                outcome: Some(ToolOutcomeSummary::File {
                    operation: "replace".to_owned(),
                    bytes: Some(2048),
                    delta_bytes: None,
                    lines: None,
                    occurrences: Some(1),
                    match_lines: vec![10],
                    matches: None,
                    file_count: None,
                    entry_count: None,
                    truncated: false,
                }),
                error_summary: None,
                images: Vec::new(),
            }),
        },
        TranscriptItem {
            id: "val1".to_owned(),
            role: TranscriptRole::System,
            body: TranscriptBody::Validation(ValidationView {
                path: Some("novels/ch1.md".to_owned()),
                passed: false,
                error_count: 1,
                warning_count: 2,
                stale: false,
                summary: "Continuity check reported findings.".to_owned(),
                findings: vec!["Timeline gap at scene 2".to_owned()],
            }),
        },
        TranscriptItem {
            id: "art1".to_owned(),
            role: TranscriptRole::System,
            body: TranscriptBody::Artifact(ArtifactCardView {
                path: "novels/ch1.md".to_owned(),
                content: "# Chapter 1\n\nRain fell softly.".to_owned(),
                truncated: false,
            }),
        },
        TranscriptItem {
            id: "a1".to_owned(),
            role: TranscriptRole::Assistant,
            body: TranscriptBody::Assistant {
                content: "Draft updated with **clear** pacing.".to_owned(),
                engine: Some("stage".to_owned()),
                model: Some("gpt-4o".to_owned()),
                reasoning: Some(ReasoningView {
                    content: "Check pacing\nVerify motif".to_owned(),
                    streaming: false,
                }),
                stage: None,
            },
        },
    ];

    // 80x24 compact layout: sidebar hidden, header/messages/composer/footer all fit.
    let mut focus_compact = ArtifactFocusState::new();
    let mut vp_compact = TranscriptViewport::new();
    let mut term80 = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut result80 = None;
    term80
        .draw(|frame| {
            let mut state = ChatPageState {
                header: &header,
                sidebar: &sidebar,
                artifact_focus: &mut focus_compact,
                items: &items,
                viewport: &mut vp_compact,
                streaming_reasoning: "",
                streaming_assistant: "",
                focused_message_ids: &[],
                composer: &composer,
                composer_placeholder: "Type a message",
                composer_focused: true,
                pending_strip_text: None,
                footer: &footer,
                splash: None,
                palette,
                locale: Locale::En,
            };
            let res = render_chat_page(&mut state, frame.area(), frame.buffer_mut());
            if let Some(pos) = res.cursor {
                frame.set_cursor_position(pos);
            }
            result80 = Some(res);
        })
        .unwrap();

    let res80 = result80.unwrap();
    assert!(!res80.show_sidebar, "80-col compact mode must hide sidebar");
    assert!(!res80.show_empty_hero);
    assert!(res80.cursor.is_some());
    let text80 = buffer_text(term80.backend());
    assert!(text80.contains("Stage"));
    assert!(text80.contains("YOLO"));
    assert!(text80.contains("Draft next beat"));
    assert!(text80.contains("ctx 12.0k/128.0k 9%"));
    assert!(
        !text80.contains("┌─ Artifacts ─"),
        "sidebar sections must stay hidden at 80 columns"
    );
    // De-duplicated footer: session usage omitted when identical to single turn usage.
    assert!(!text80.contains("session ↑12.0k"));

    // 140x40 wide layout: sidebar visible with ASCII-frame section headers and full cards.
    let mut focus_wide = ArtifactFocusState::new();
    let mut vp_wide = TranscriptViewport::new();
    let mut term140 = Terminal::new(TestBackend::new(140, 40)).unwrap();
    let mut result140 = None;
    term140
        .draw(|frame| {
            let mut state = ChatPageState {
                header: &header,
                sidebar: &sidebar,
                artifact_focus: &mut focus_wide,
                items: &items,
                viewport: &mut vp_wide,
                streaming_reasoning: "",
                streaming_assistant: "",
                focused_message_ids: &["a1"],
                composer: &composer,
                composer_placeholder: "Type a message",
                composer_focused: true,
                pending_strip_text: None,
                footer: &footer,
                splash: None,
                palette,
                locale: Locale::En,
            };
            result140 = Some(render_chat_page(
                &mut state,
                frame.area(),
                frame.buffer_mut(),
            ));
        })
        .unwrap();

    let res140 = result140.unwrap();
    assert!(res140.show_sidebar);
    let text140 = buffer_text(term140.backend());
    assert!(text140.contains("┌─ Status ─"));
    assert!(text140.contains("┌─ Session ─"));
    assert!(text140.contains("┌─ Skills & Agents ─"));
    assert!(text140.contains("┌─ Artifacts ─"));
    assert!(text140.contains("▣ Stage·gpt-4o"));
    assert!(text140.contains("Draft updated with clear pacing."));
    assert!(text140.contains("thinking collapsed"));
    assert!(text140.contains("✗ 1 · ⚠ 2"));
}

#[test]
fn empty_hero_renders_notices_then_stays_hidden_over_compacted_history() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let header = sample_header();
    let sidebar = sample_sidebar();
    let footer = sample_footer();
    let composer = ComposerState::new();

    let notice_only = vec![TranscriptItem {
        id: "sys-yolo".to_owned(),
        role: TranscriptRole::System,
        body: TranscriptBody::System {
            text: "DANGER: YOLO enabled for this process.".to_owned(),
            is_error: false,
            is_compact_summary: false,
        },
    }];

    let mut focus = ArtifactFocusState::new();
    let mut vp = TranscriptViewport::new();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut hero_shown = false;
    term.draw(|frame| {
        let mut state = ChatPageState {
            header: &header,
            sidebar: &sidebar,
            artifact_focus: &mut focus,
            items: &notice_only,
            viewport: &mut vp,
            streaming_reasoning: "",
            streaming_assistant: "",
            focused_message_ids: &[],
            composer: &composer,
            composer_placeholder: "Type here",
            composer_focused: true,
            pending_strip_text: None,
            footer: &footer,
            splash: None,
            palette,
            locale: Locale::ZhCn,
        };
        hero_shown = render_chat_page(&mut state, frame.area(), frame.buffer_mut()).show_empty_hero;
    })
    .unwrap();

    assert!(hero_shown);
    let frame = buffer_text(term.backend());
    assert!(frame.contains("DANGER: YOLO enabled for this process."));
    assert!(frame.contains("PRISM VESICLE"));
    assert!(frame.contains("one beam in, the spectrum out"));
    assert!(frame.contains(":%@@%:"));
    assert!(frame.contains("输入消息开始对话"));

    // After compaction, a host compact-summary record prevents Empty Hero from reappearing.
    let compacted = vec![TranscriptItem {
        id: "compact-1".to_owned(),
        role: TranscriptRole::System,
        body: TranscriptBody::System {
            text: "Summary of compacted turns".to_owned(),
            is_error: false,
            is_compact_summary: true,
        },
    }];
    term.draw(|frame| {
        let mut state = ChatPageState {
            header: &header,
            sidebar: &sidebar,
            artifact_focus: &mut focus,
            items: &compacted,
            viewport: &mut vp,
            streaming_reasoning: "",
            streaming_assistant: "",
            focused_message_ids: &[],
            composer: &composer,
            composer_placeholder: "Type here",
            composer_focused: true,
            pending_strip_text: None,
            footer: &footer,
            splash: None,
            palette,
            locale: Locale::ZhCn,
        };
        hero_shown = render_chat_page(&mut state, frame.area(), frame.buffer_mut()).show_empty_hero;
    })
    .unwrap();
    assert!(!hero_shown);
    let after = buffer_text(term.backend());
    assert!(after.contains("Summary of compacted turns"));
    assert!(!after.contains("one beam in, the spectrum out"));
}

#[test]
fn artifact_focus_alt_a_renders_untruncated_cjk_strip_and_auto_clears_when_sidebar_hides() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let header = sample_header();
    let sidebar = sample_sidebar();
    let footer = sample_footer();
    let composer = ComposerState::new();
    let mut focus = ArtifactFocusState::new();
    let mut vp = TranscriptViewport::new();

    assert!(focus.enter(true, false, &sidebar.artifacts, None));
    assert_eq!(
        focus.focused_path(),
        Some("workspace/溪因_scenario_want_day_extremely_long_filename.md")
    );

    // Wide layout renders the untruncated preview strip above the workspace.
    let mut term140 = Terminal::new(TestBackend::new(140, 40)).unwrap();
    let mut focus_active = false;
    term140
        .draw(|frame| {
            let mut state = ChatPageState {
                header: &header,
                sidebar: &sidebar,
                artifact_focus: &mut focus,
                items: &[],
                viewport: &mut vp,
                streaming_reasoning: "",
                streaming_assistant: "",
                focused_message_ids: &[],
                composer: &composer,
                composer_placeholder: "Type here",
                composer_focused: true,
                pending_strip_text: None,
                footer: &footer,
                splash: None,
                palette,
                locale: Locale::En,
            };
            let res = render_chat_page(&mut state, frame.area(), frame.buffer_mut());
            focus_active = res.artifact_focus_active;
            assert!(
                res.cursor.is_none(),
                "composer loses cursor while Alt+A active"
            );
        })
        .unwrap();
    assert!(focus_active);
    let text140 = buffer_text(term140.backend());
    assert!(text140.contains("Artifact 1/2"));
    assert!(text140.contains("workspace/溪因_scenario_want_day_extremely_long_filename.md"));

    // Down moves to artifact #2; Enter returns 1-based index 2 and exits.
    assert_eq!(
        focus.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &sidebar.artifacts
        ),
        ArtifactFocusKeyResult::Moved("novels/第一章/开篇草案.md".to_owned())
    );
    assert_eq!(
        focus.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &sidebar.artifacts
        ),
        ArtifactFocusKeyResult::OpenPreview {
            index: 2,
            path: "novels/第一章/开篇草案.md".to_owned(),
        }
    );
    assert!(!focus.is_active());

    // Re-enter focus, then resize to 80x24 where sidebar hides -> focus must clear automatically!
    assert!(focus.enter(true, false, &sidebar.artifacts, None));
    let mut term80 = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term80
        .draw(|frame| {
            let mut state = ChatPageState {
                header: &header,
                sidebar: &sidebar,
                artifact_focus: &mut focus,
                items: &[],
                viewport: &mut vp,
                streaming_reasoning: "",
                streaming_assistant: "",
                focused_message_ids: &[],
                composer: &composer,
                composer_placeholder: "Type here",
                composer_focused: true,
                pending_strip_text: None,
                footer: &footer,
                splash: None,
                palette,
                locale: Locale::En,
            };
            let res = render_chat_page(&mut state, frame.area(), frame.buffer_mut());
            assert!(!res.show_sidebar);
            assert!(!res.artifact_focus_active);
        })
        .unwrap();
    assert!(
        !focus.is_active(),
        "Alt+A focus must clear automatically when sidebar hides"
    );
}

#[test]
fn composer_keys_history_cjk_wrap_and_vision_gate_match_contract() {
    let mut history = ComposerHistory::new();
    history.record("first prompt".to_owned(), Vec::new(), Vec::new());
    history.record("second prompt".to_owned(), Vec::new(), Vec::new());

    // Soft-wrapped CJK + combining cluster navigation
    let mut state = ComposerState::with_value("中文内容e\u{0301}中文内容", 0);
    state.cursor = state.value.len();
    let layout = layout_composer_text(&state.value, state.cursor, 8, 2);
    assert!(layout.lines.len() >= 2);
    let coords = composer_cursor_coords(&state.value, state.cursor, &layout);
    assert!(coords.row < 2);

    // Up moves within soft-wrapped line before hitting HistoryUp
    let up1 = state.apply_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), Some(8));
    assert!(up1.action.is_none());
    let up2 = state.apply_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), Some(8));
    let up3 = if up2.action.is_none() {
        state.apply_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), Some(8))
    } else {
        up2
    };
    assert_eq!(up3.action, Some(ComposerAction::HistoryUp));
    assert!(history.recall_up(&mut state));
    assert_eq!(state.value, "second prompt");
    assert!(history.recall_up(&mut state));
    assert_eq!(state.value, "first prompt");
    assert!(history.recall_down(&mut state));
    assert_eq!(state.value, "second prompt");
    assert!(history.recall_down(&mut state));
    assert_eq!(state.value, "中文内容e\u{0301}中文内容");

    // Ctrl+B is NOT consumed (global candidate-tree shortcut)
    let ctrl_b = state.apply_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        Some(40),
    );
    assert!(!ctrl_b.handled);

    // Ctrl+V and Alt+V emit PasteImageRequested
    for mods in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
        let paste_req = state.apply_key(KeyEvent::new(KeyCode::Char('v'), mods), Some(40));
        assert!(paste_req.handled);
        assert_eq!(paste_req.action, Some(ComposerAction::PasteImageRequested));
    }

    // Vision gate rejects cleanly without dropping text draft
    let before_draft = state.value.clone();
    let png = b"\x89PNG\r\n\x1a\npayload";
    let rejected =
        state.handle_clipboard_image(Some(png), false, Locale::En, |_, _| unreachable!());
    assert!(matches!(
        rejected,
        ImagePasteOutcome::VisionUnsupported { ref message } if message.contains("vision")
    ));
    assert_eq!(state.value, before_draft);

    // Vision-enabled model attaches image pill cleanly
    let attached = state.handle_clipboard_image(Some(png), true, Locale::En, |bytes, media| {
        ComposerAttachment {
            id: "hash-1".to_owned(),
            media_type: media.to_owned(),
            bytes: bytes.len(),
            source: "clipboard".to_owned(),
            filename: Some("clipboard.png".to_owned()),
            source_path: None,
        }
    });
    assert!(matches!(
        attached,
        ImagePasteOutcome::Attached { index: 1, .. }
    ));
    assert!(state.value.contains("[Image #1]"));

    // Cursor-following viewport shows `⋯ ` indicator when earlier wrapped lines scroll above
    let lines = render_composer_lines("abcdefghijklmnopqrstuvwx", 24, "placeholder", 8, 2);
    assert_eq!(lines[0].text, "⋯ klmnop");
    assert_eq!(lines[1].text, "qrstuvwx");
}

#[test]
fn splash_renders_frozen_frame_for_reduced_motion_and_dismisses_on_input() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let header = sample_header();
    let sidebar = sample_sidebar();
    let footer = sample_footer();
    let composer = ComposerState::new();
    let mut focus = ArtifactFocusState::new();
    let mut vp = TranscriptViewport::new();
    let mut splash = SplashViewState::from_capabilities(true, true, true);
    assert_eq!(splash.mode, SplashMode::Frozen);

    let mut term = Terminal::new(TestBackend::new(80, 30)).unwrap();
    term.draw(|frame| {
        let mut state = ChatPageState {
            header: &header,
            sidebar: &sidebar,
            artifact_focus: &mut focus,
            items: &[],
            viewport: &mut vp,
            streaming_reasoning: "",
            streaming_assistant: "",
            focused_message_ids: &[],
            composer: &composer,
            composer_placeholder: "Type here",
            composer_focused: true,
            pending_strip_text: None,
            footer: &footer,
            splash: Some(&splash),
            palette,
            locale: Locale::En,
        };
        let res = render_chat_page(&mut state, frame.area(), frame.buffer_mut());
        assert!(res.cursor.is_none());
    })
    .unwrap();
    let splash_frame = buffer_text(term.backend());
    assert!(splash_frame.contains("PRISM VESICLE"));
    assert!(splash_frame.contains('@'));

    // Any keypress dismisses splash immediately and yields live shell underneath.
    splash.dismiss_on_input();
    assert!(!splash.is_visible());
}

#[test]
fn stage_prose_first_toggle_provider_failure_and_clipboard_builders_hold_invariants() {
    let palette = ThemePalette::for_mode(ThemeMode::Light);
    let opening = "Rain tapped the roof.\n<!--\n## Scene Logic\nSecret note.\n-->";
    let mut item = TranscriptItem {
        id: "stage-open".to_owned(),
        role: TranscriptRole::Assistant,
        body: TranscriptBody::Assistant {
            content: opening.to_owned(),
            engine: Some("stage".to_owned()),
            model: None,
            reasoning: None,
            stage: StagePacketView::parse(opening, true, false),
        },
    };
    let failure = TranscriptItem {
        id: "fail-1".to_owned(),
        role: TranscriptRole::System,
        body: TranscriptBody::ProviderFailure(ProviderFailureView {
            title: "Rate limit".to_owned(),
            hint: Some("Wait a moment and retry.".to_owned()),
            status: Some(429),
            provider_id: Some("openai".to_owned()),
            retryable: true,
            message: "Too many requests".to_owned(),
        }),
    };

    let normal_text: String = build_transcript_lines(
        &[item.clone(), failure.clone()],
        TranscriptRenderOptions {
            width: 80,
            reasoning_mode: ReasoningMode::Hidden,
            active_engine: Some("stage"),
            focused_message_ids: &[],
            streaming_reasoning: "",
            streaming_assistant: "",
            palette,
        },
    )
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    assert!(normal_text.contains("Rain tapped the roof."));
    assert!(!normal_text.contains("Scene Logic"));
    assert!(normal_text.contains("HTTP 429"));

    assert!(item.toggle_stage_details());
    let expanded_text: String = build_transcript_lines(
        &[item],
        TranscriptRenderOptions {
            width: 80,
            reasoning_mode: ReasoningMode::Hidden,
            active_engine: Some("stage"),
            focused_message_ids: &[],
            streaming_reasoning: "",
            streaming_assistant: "",
            palette,
        },
    )
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    assert!(expanded_text.contains("Scene Logic"));
    assert!(expanded_text.contains("<!--"));

    // ToolCard read footer omits byte count; Process call renders live status row.
    let read_result = TranscriptItem {
        id: "t-read".to_owned(),
        role: TranscriptRole::Tool,
        body: TranscriptBody::Tool(ToolCardView {
            stage: ToolStage::Result,
            name: "read_file".to_owned(),
            target: "README.md".to_owned(),
            ok: true,
            hunk_header: None,
            diff_lines: Vec::new(),
            outcome: Some(ToolOutcomeSummary::File {
                operation: "read".to_owned(),
                bytes: Some(4096),
                delta_bytes: None,
                lines: Some(42),
                occurrences: None,
                match_lines: Vec::new(),
                matches: None,
                file_count: None,
                entry_count: None,
                truncated: false,
            }),
            error_summary: None,
            images: Vec::new(),
        }),
    };
    let proc_call = TranscriptItem {
        id: "t-proc".to_owned(),
        role: TranscriptRole::Tool,
        body: TranscriptBody::Tool(ToolCardView {
            stage: ToolStage::Call,
            name: "shell_exec".to_owned(),
            target: "cargo test".to_owned(),
            ok: true,
            hunk_header: None,
            diff_lines: Vec::new(),
            outcome: Some(ToolOutcomeSummary::Process {
                status: "running".to_owned(),
                shell: "bash".to_owned(),
                duration_ms: 1500,
                exit_code: None,
                timed_out: false,
                aborted: false,
                task_id: Some("bg-7".to_owned()),
                background: true,
                stdout_bytes: 120,
                stderr_bytes: 0,
                truncated: false,
                preview_lines: vec![ProcessPreviewLine {
                    text: "running 12 tests".to_owned(),
                    stderr: false,
                }],
            }),
            error_summary: None,
            images: Vec::new(),
        }),
    };
    let tool_text: String = build_transcript_lines(
        &[read_result, proc_call],
        TranscriptRenderOptions {
            width: 80,
            reasoning_mode: ReasoningMode::Hidden,
            active_engine: None,
            focused_message_ids: &[],
            streaming_reasoning: "",
            streaming_assistant: "",
            palette,
        },
    )
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    assert!(tool_text.contains("read · 42 lines"));
    assert!(!tool_text.contains("4.0KB"));
    assert!(tool_text.contains("Running… · bg-7 · bash · 1.5s"));

    // Sidebar retains pending-delivery completed child agents and scrolls focused artifact into view.
    let mut rich_sidebar = sample_sidebar();
    rich_sidebar.agents.push(AgentCardView {
        run_id: "run-2".to_owned(),
        handle: "critic".to_owned(),
        profile_id: "reviewer".to_owned(),
        mode: "background".to_owned(),
        description: "Review draft".to_owned(),
        status: AgentCardStatus::Completed,
        delivery: Some("pending".to_owned()),
        progress: None,
        result_preview: None,
        tool_uses: None,
        total_tokens: None,
        elapsed_ms: None,
        parent_session_id: Some("sess-1".to_owned()),
    });
    for i in 1..=25 {
        rich_sidebar.artifacts.push(SidebarArtifact {
            path: format!("novels/chapter_{i:02}.md"),
            quality_warning: false,
        });
    }
    let mut side_term = Terminal::new(TestBackend::new(34, 24)).unwrap();
    side_term
        .draw(|frame| {
            render_sidebar(
                &rich_sidebar,
                None,
                frame.area(),
                frame.buffer_mut(),
                palette,
            );
        })
        .unwrap();
    assert!(buffer_text(side_term.backend()).contains("critic · completed · ready"));

    let last_path = "novels/chapter_25.md";
    side_term
        .draw(|frame| {
            render_sidebar(
                &rich_sidebar,
                Some(last_path),
                frame.area(),
                frame.buffer_mut(),
                palette,
            );
        })
        .unwrap();
    assert!(
        buffer_text(side_term.backend()).contains("chapter_25.md"),
        "focused artifact row must scroll into view inside a short sidebar"
    );

    // Degenerate tiny and 0x0 viewports must never panic.
    let header = sample_header();
    let sidebar = sample_sidebar();
    let footer = sample_footer();
    let composer = ComposerState::new();
    let mut focus = ArtifactFocusState::new();
    let mut vp = TranscriptViewport::new();
    for (w, h) in [(0u16, 0u16), (10, 4)] {
        let mut tiny_term = Terminal::new(TestBackend::new(w.max(1), h.max(1))).unwrap();
        tiny_term
            .draw(|frame| {
                let mut state = ChatPageState {
                    header: &header,
                    sidebar: &sidebar,
                    artifact_focus: &mut focus,
                    items: &[],
                    viewport: &mut vp,
                    streaming_reasoning: "",
                    streaming_assistant: "",
                    focused_message_ids: &[],
                    composer: &composer,
                    composer_placeholder: "",
                    composer_focused: true,
                    pending_strip_text: Some("Pending decision"),
                    footer: &footer,
                    splash: None,
                    palette,
                    locale: Locale::En,
                };
                render_chat_page(&mut state, Rect::new(0, 0, w, h), frame.buffer_mut());
            })
            .unwrap();
    }
}
