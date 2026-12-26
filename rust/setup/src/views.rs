use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};
use vesicle_i18n::{Locale, MessageKey, t_for};
use vesicle_tui::{
    brand::{COMPACT_MARK, render_mark_lines},
    format::{display_width, truncate_line},
    theme::ThemePalette,
};

use crate::state::{
    ENGINE_IDS, SetupChoiceItem, SetupMultiSelectChoice, SetupProviderPreset, SetupState,
    SetupStep, is_setup_input_step, is_setup_secret_step, setup_choice_items, setup_is_busy,
    setup_multi_select_choices,
};

pub fn mask_value(value: &str) -> String {
    value.chars().map(|_| '•').collect()
}

pub const fn setup_uses_compact_height(height: u16, step: SetupStep) -> bool {
    let threshold = match step {
        SetupStep::Review => 27,
        _ => 24,
    };
    height < threshold
}

pub fn setup_multi_select_visible_row_limit(height: u16) -> usize {
    let structural = if setup_uses_compact_height(height, SetupStep::Models) {
        6
    } else {
        17
    };
    usize::from(height.saturating_sub(structural)).clamp(5, 14)
}

pub fn render_setup_frame(
    frame: &mut Frame<'_>,
    state: &SetupState,
    palette: &ThemePalette,
    locale: Locale,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    // Fill background with active theme palette background.
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.bg)),
        area,
    );

    let compact = setup_uses_compact_height(area.height, state.step);
    let pad_x: u16 = if area.width < 64 { 1 } else { 2 };
    let pad_y: u16 = if compact { 0 } else { 1 };
    let padded = inset_rect(area, pad_x, pad_y);
    if padded.width == 0 || padded.height == 0 {
        return;
    }

    let header_height: u16 = if compact { 1 } else { 2 };
    let footer_height: u16 = if compact { 1 } else { 2 };
    let gap: u16 = if compact { 0 } else { 1 };

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height),
            Constraint::Length(gap),
            Constraint::Min(3),
            Constraint::Length(gap),
            Constraint::Length(footer_height),
        ])
        .split(padded);

    render_header(frame, vertical[0], state.step, compact, palette, locale);
    render_panel(frame, vertical[2], state, compact, palette, locale);
    render_footer(frame, vertical[4], state, compact, palette, locale);
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    step: SetupStep,
    compact: bool,
    palette: &ThemePalette,
    locale: Locale,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = usize::from(area.width);
    let title = t_for(locale, MessageKey::SetupTitle, &[]);
    let mut lines = vec![Line::from(Span::styled(
        clip_text(&title, width),
        Style::default()
            .fg(palette.brand)
            .add_modifier(Modifier::BOLD),
    ))];
    if !compact && area.height >= 2 {
        lines.push(Line::from(Span::styled(
            clip_text(&progress_label(step, locale), width),
            Style::default().fg(palette.text_dim),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &SetupState,
    compact: bool,
    palette: &ThemePalette,
    locale: Locale,
) {
    if area.height < 3 || area.width < 4 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.panel_border))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let panel_pad_x: u16 = if area.width < 64 { 1 } else { 2 };
    let panel_pad_y: u16 = if compact { 0 } else { 1 };
    let content = inset_rect(inner, panel_pad_x, panel_pad_y);
    if content.width == 0 || content.height == 0 {
        return;
    }

    let mark_height = COMPACT_MARK.len() as u16;
    let show_welcome_mark =
        state.step == SetupStep::Welcome && content.width >= 68 && content.height >= mark_height;
    let text_content = if show_welcome_mark {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(36), Constraint::Length(22)])
            .split(content);
        let mark_top = cols[1].height.saturating_sub(mark_height) / 2;
        let mark_area = Rect {
            x: cols[1].x,
            y: cols[1].y.saturating_add(mark_top),
            width: cols[1].width,
            height: mark_height,
        };
        let mark_lines = render_mark_lines(COMPACT_MARK, palette.mode, 1.0);
        frame.render_widget(Paragraph::new(mark_lines), mark_area);
        cols[0]
    } else {
        content
    };

    let width = usize::from(text_content.width);
    let desc_rows: u16 = if compact { 0 } else { 1 };
    let top_gap: u16 = if compact { 0 } else { 1 };
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(desc_rows),
            Constraint::Length(top_gap),
            Constraint::Min(1),
        ])
        .split(text_content);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            clip_text(page_title(state.step, locale), width),
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ))),
        sections[0],
    );

    if !compact && sections[1].height > 0 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                clip_text(page_description(state.step, locale), width),
                Style::default().fg(palette.text_secondary),
            ))),
            sections[1],
        );
    }

    let body = sections[3];
    if body.height == 0 || body.width == 0 {
        return;
    }

    if is_setup_input_step(state.step) {
        render_input_page(frame, body, state, palette, locale);
    } else if setup_is_busy(state.step) {
        render_busy_page(frame, body, palette, locale);
    } else {
        match state.step {
            SetupStep::Models | SetupStep::McpEngines => {
                render_multi_select_page(frame, body, state, palette, locale);
            }
            SetupStep::Review => render_review_page(frame, body, state, compact, palette, locale),
            SetupStep::McpResult => render_mcp_result_page(frame, body, state, palette, locale),
            _ => {
                let items = setup_choice_items(state, locale);
                render_option_list(frame, body, &items, state.selected_index, palette);
            }
        }
    }
}

fn render_busy_page(frame: &mut Frame<'_>, area: Rect, palette: &ThemePalette, locale: Locale) {
    let label = match locale {
        Locale::En => "Working...",
        Locale::ZhCn => "处理中...",
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            clip_text(label, usize::from(area.width)),
            Style::default().fg(palette.warn),
        ))),
        area,
    );
}

fn render_input_page(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &SetupState,
    palette: &ThemePalette,
    locale: Locale,
) {
    let width = usize::from(area.width);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(if area.height >= 6 { 1 } else { 0 }),
            Constraint::Length(3.min(area.height.saturating_sub(1).max(1))),
            Constraint::Length(1),
        ])
        .split(area);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            clip_text(
                &input_label(state.step, state.provider_preset, locale),
                width,
            ),
            Style::default().fg(palette.text_secondary),
        ))),
        rows[0],
    );

    let box_area = rows[2];
    if box_area.height >= 3 && box_area.width >= 4 {
        let input_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette.brand_dim))
            .style(Style::default().bg(palette.bg));
        let inner = input_block.inner(box_area);
        frame.render_widget(input_block, box_area);

        let text_area = inset_rect(inner, 1, 0);
        if text_area.width > 0 && text_area.height > 0 {
            let max_cols = usize::from(text_area.width);
            if state.input.value.is_empty() {
                let placeholder = input_placeholder(state.step, locale);
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        clip_text(placeholder, max_cols),
                        Style::default().fg(palette.text_dim),
                    ))),
                    text_area,
                );
                frame.set_cursor_position((text_area.x, text_area.y));
            } else {
                let displayed = if is_setup_secret_step(state.step) {
                    mask_value(&state.input.value)
                } else {
                    state.input.value.clone()
                };
                let (visible, cursor_col) =
                    horizontal_input_window(&displayed, state.input.cursor, max_cols);
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        visible,
                        Style::default().fg(palette.text_primary),
                    ))),
                    text_area,
                );
                let cursor_x = text_area
                    .x
                    .saturating_add(cursor_col.min(max_cols.saturating_sub(1)) as u16);
                frame.set_cursor_position((cursor_x, text_area.y));
            }
        }
    }

    if rows[3].height > 0 {
        let hint = match locale {
            Locale::En => "Enter continues · Esc goes back",
            Locale::ZhCn => "Enter 继续 · Esc 返回",
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                clip_text(hint, width),
                Style::default().fg(palette.text_dim),
            ))),
            rows[3],
        );
    }
}

fn render_multi_select_page(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &SetupState,
    palette: &ThemePalette,
    locale: Locale,
) {
    let width = usize::from(area.width);
    let hint_rows: u16 = u16::from(area.height >= 2);
    let list_budget = usize::from(area.height.saturating_sub(hint_rows)).max(1);
    let row_limit = setup_multi_select_visible_row_limit(frame.area().height).min(list_budget);

    let values: Vec<String> = match state.step {
        SetupStep::Models => state.models.clone(),
        _ => ENGINE_IDS.iter().map(|id| (*id).to_owned()).collect(),
    };
    let choices = setup_multi_select_choices(&values);
    let (start, visible) = visible_window(&choices, state.selected_index, row_limit);

    let back_label = t_for(locale, MessageKey::CommonBack, &[]);
    let back_detail = match locale {
        Locale::En => "Return to the previous step",
        Locale::ZhCn => "返回上一步",
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(visible.len() + 1);
    for (offset, item) in visible.iter().enumerate() {
        let absolute = start + offset;
        let selected = absolute == state.selected_index;
        let prefix = if selected { ">" } else { " " };
        let content = match item {
            SetupMultiSelectChoice::Back => {
                format!("{prefix} {back_label}  — {back_detail}")
            }
            SetupMultiSelectChoice::Value(value) => {
                let checked = match state.step {
                    SetupStep::Models => state.selected_models.iter().any(|m| m == value),
                    _ => state.mcp_draft.enabled_engines.iter().any(|e| e == value),
                };
                format!("{prefix} [{}] {value}", if checked { "x" } else { " " })
            }
        };
        let style = if selected {
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.text_secondary)
        };
        lines.push(Line::from(Span::styled(clip_text(&content, width), style)));
    }

    if hint_rows > 0 {
        let hint = match (locale, state.step) {
            (Locale::En, SetupStep::Models) => {
                "Space toggles · A adds a model · Enter continues · Esc goes back"
            }
            (Locale::ZhCn, SetupStep::Models) => {
                "空格切换 · A 手动添加模型 · Enter 继续 · Esc 返回"
            }
            (Locale::En, _) => "Space toggles · Enter tests connection · Esc goes back",
            (Locale::ZhCn, _) => "空格切换 · Enter 测试连接 · Esc 返回",
        };
        lines.push(Line::from(Span::styled(
            clip_text(hint, width),
            Style::default().fg(palette.text_dim),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_review_page(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &SetupState,
    compact: bool,
    palette: &ThemePalette,
    locale: Locale,
) {
    let width = usize::from(area.width);
    let summary_lines = review_summary_lines(state, compact, locale);
    let summary_height = summary_lines.len() as u16;
    let spacer: u16 = u16::from(area.height > summary_height + 4);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(summary_height),
            Constraint::Length(spacer),
            Constraint::Min(1),
        ])
        .split(area);

    let summary_widget_lines: Vec<Line<'static>> = summary_lines
        .into_iter()
        .map(|text| {
            Line::from(Span::styled(
                clip_text(&text, width),
                Style::default().fg(palette.text_secondary),
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(summary_widget_lines), sections[0]);

    let items = setup_choice_items(state, locale);
    render_option_list(frame, sections[2], &items, state.selected_index, palette);
}

fn review_summary_lines(state: &SetupState, compact: bool, locale: Locale) -> Vec<String> {
    let preset_label = state.provider_preset.label(locale);
    let tavily_set = !state.tavily_api_key.is_empty();
    let mcp_count = state.mcp_servers.len();
    let mode_str = state.permission_mode.as_str();
    match locale {
        Locale::En => {
            let mut lines = vec![
                format!("Provider  {preset_label} · {}", state.base_url),
                format!(
                    "Models    {} selected · default {}",
                    state.selected_models.len(),
                    state.default_model
                ),
            ];
            if compact {
                lines.push(format!(
                    "Permission {mode_str} · Tavily {} · MCP {mcp_count}",
                    if tavily_set { "on" } else { "off" }
                ));
            } else {
                lines.push(format!(
                    "Tavily    {}",
                    if tavily_set { "configured" } else { "skipped" }
                ));
                lines.push(format!("MCP       {mcp_count} server(s)"));
                lines.push(format!(
                    "Permission {mode_str} · shell default off / existing setting preserved"
                ));
            }
            lines.push(format!(
                "First run {}",
                if state.project_directory.is_empty() {
                    "skipped; no project is pinned"
                } else {
                    state.project_directory.as_str()
                }
            ));
            lines
        }
        Locale::ZhCn => {
            let mut lines = vec![
                format!("服务商    {preset_label} · {}", state.base_url),
                format!(
                    "模型      已选 {} 个 · 默认 {}",
                    state.selected_models.len(),
                    state.default_model
                ),
            ];
            if compact {
                lines.push(format!(
                    "权限      {mode_str} · Tavily {} · MCP {mcp_count}",
                    if tavily_set { "已开启" } else { "已跳过" }
                ));
            } else {
                lines.push(format!(
                    "Tavily    {}",
                    if tavily_set { "已配置" } else { "已跳过" }
                ));
                lines.push(format!("MCP       {mcp_count} 个服务器"));
                lines.push(format!(
                    "权限      {mode_str} · shell 默认关闭 / 保留已有设置"
                ));
            }
            lines.push(format!(
                "首次启动  {}",
                if state.project_directory.is_empty() {
                    "已跳过；不会固定任何项目"
                } else {
                    state.project_directory.as_str()
                }
            ));
            lines
        }
    }
}

fn render_mcp_result_page(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &SetupState,
    palette: &ThemePalette,
    locale: Locale,
) {
    let width = usize::from(area.width);
    let spacer: u16 = u16::from(area.height >= 5);
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(spacer),
            Constraint::Min(1),
        ])
        .split(area);

    let (summary, color) = if !state.mcp_test_error.is_empty() {
        (state.mcp_test_error.clone(), palette.error)
    } else {
        let count = state
            .mcp_test_result
            .as_ref()
            .map_or(0, |result| result.tool_count);
        let server_name = state
            .mcp_test_result
            .as_ref()
            .and_then(|result| result.server_name.as_deref());
        let text = match (locale, server_name) {
            (Locale::En, Some(name)) => format!("Connected to {name}; {count} tools found."),
            (Locale::En, None) => format!("Connected; {count} tools found."),
            (Locale::ZhCn, Some(name)) => format!("已连接到 {name}，发现 {count} 个工具。"),
            (Locale::ZhCn, None) => format!("连接成功，发现 {count} 个工具。"),
        };
        (text, palette.success)
    };

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            clip_text(&summary, width),
            Style::default().fg(color),
        ))),
        sections[0],
    );

    let items = setup_choice_items(state, locale);
    render_option_list(frame, sections[2], &items, state.selected_index, palette);
}

fn render_option_list(
    frame: &mut Frame<'_>,
    area: Rect,
    items: &[SetupChoiceItem],
    selected_index: usize,
    palette: &ThemePalette,
) {
    if area.height == 0 || area.width == 0 || items.is_empty() {
        return;
    }
    let width = usize::from(area.width);
    let limit = usize::from(area.height);
    let (start, visible) = visible_window(items, selected_index, limit);

    let lines: Vec<Line<'static>> = visible
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let selected = start + offset == selected_index;
            let prefix = if selected { ">" } else { " " };
            let text = match &item.detail {
                Some(detail) if !detail.is_empty() => {
                    format!("{prefix} {}  — {detail}", item.label)
                }
                _ => format!("{prefix} {}", item.label),
            };
            let style = if selected {
                Style::default()
                    .fg(palette.text_primary)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette.text_secondary)
            };
            Line::from(Span::styled(clip_text(&text, width), style))
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &SetupState,
    compact: bool,
    palette: &ThemePalette,
    locale: Locale,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = usize::from(area.width);
    let status_color = if state.status_is_error || status_looks_like_error(&state.status) {
        palette.error
    } else {
        palette.text_secondary
    };
    let mut lines = vec![Line::from(Span::styled(
        clip_text(&state.status, width),
        Style::default().fg(status_color),
    ))];
    if !compact && area.height >= 2 {
        let notice = match locale {
            Locale::En => "Secrets stay in .env; Setup never writes them to YAML or logs.",
            Locale::ZhCn => "密钥仅保存在 .env 中；引导配置绝不会将密钥写入 YAML 或日志。",
        };
        lines.push(Line::from(Span::styled(
            clip_text(notice, width),
            Style::default().fg(palette.text_dim),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn progress_label(step: SetupStep, locale: Locale) -> String {
    const ORDER: [SetupStep; 12] = [
        SetupStep::Welcome,
        SetupStep::ProviderProtocol,
        SetupStep::BaseUrl,
        SetupStep::ApiKey,
        SetupStep::Models,
        SetupStep::DefaultModel,
        SetupStep::TavilyChoice,
        SetupStep::McpChoice,
        SetupStep::Permissions,
        SetupStep::ProjectChoice,
        SetupStep::Review,
        SetupStep::Complete,
    ];
    let canonical = match step {
        SetupStep::Discovering | SetupStep::DiscoveryError => SetupStep::ApiKey,
        SetupStep::AddModel => SetupStep::Models,
        SetupStep::TavilyKey => SetupStep::TavilyChoice,
        SetupStep::McpName
        | SetupStep::McpUrl
        | SetupStep::McpAuth
        | SetupStep::McpHeader
        | SetupStep::McpSecret
        | SetupStep::McpEngines
        | SetupStep::McpTesting
        | SetupStep::McpResult
        | SetupStep::McpMore => SetupStep::McpChoice,
        SetupStep::Project => SetupStep::ProjectChoice,
        SetupStep::Saving | SetupStep::SaveError => SetupStep::Review,
        other => other,
    };
    let current = ORDER
        .iter()
        .position(|entry| *entry == canonical)
        .unwrap_or(0)
        + 1;
    t_for(
        locale,
        MessageKey::SetupStepProgress,
        &[("current", current.into()), ("total", ORDER.len().into())],
    )
}

fn input_label(step: SetupStep, preset: SetupProviderPreset, locale: Locale) -> String {
    match (locale, step) {
        (Locale::En, SetupStep::BaseUrl) => format!("{} Base URL", preset.label(locale)),
        (Locale::ZhCn, SetupStep::BaseUrl) => format!("{} Base URL", preset.label(locale)),
        (Locale::En, SetupStep::ApiKey) => "Provider API key".into(),
        (Locale::ZhCn, SetupStep::ApiKey) => "服务商 API 密钥".into(),
        (Locale::En, SetupStep::AddModel) => "Exact model id".into(),
        (Locale::ZhCn, SetupStep::AddModel) => "准确模型 ID".into(),
        (Locale::En, SetupStep::TavilyKey) => "Tavily API key".into(),
        (Locale::ZhCn, SetupStep::TavilyKey) => "Tavily API 密钥".into(),
        (Locale::En, SetupStep::McpName) => "MCP server name".into(),
        (Locale::ZhCn, SetupStep::McpName) => "MCP 服务器名称".into(),
        (Locale::En, SetupStep::McpUrl) => "MCP Streamable HTTP URL".into(),
        (Locale::ZhCn, SetupStep::McpUrl) => "MCP Streamable HTTP URL".into(),
        (Locale::En, SetupStep::McpHeader) => "Authentication header name".into(),
        (Locale::ZhCn, SetupStep::McpHeader) => "认证请求头名称".into(),
        (Locale::En, SetupStep::McpSecret) => "MCP authentication secret".into(),
        (Locale::ZhCn, SetupStep::McpSecret) => "MCP 认证密钥".into(),
        (Locale::En, SetupStep::Project) => "One-time first-launch folder".into(),
        (Locale::ZhCn, SetupStep::Project) => "一次性首次启动文件夹".into(),
        _ => String::new(),
    }
}

fn input_placeholder(step: SetupStep, locale: Locale) -> &'static str {
    match (locale, step) {
        (_, SetupStep::BaseUrl) => "https://api.example.com/v1",
        (Locale::En, SetupStep::ApiKey) => "Paste the key; it is masked",
        (Locale::ZhCn, SetupStep::ApiKey) => "粘贴密钥（输入将掩码显示）",
        (_, SetupStep::AddModel) => "provider-model-id",
        (_, SetupStep::TavilyKey) => "tvly-...",
        (Locale::En, SetupStep::McpName) => "Research server",
        (Locale::ZhCn, SetupStep::McpName) => "研究工具服务器",
        (_, SetupStep::McpUrl) => "https://mcp.example.com/mcp",
        (_, SetupStep::McpHeader) => "X-API-Key",
        (Locale::En, SetupStep::McpSecret) => "Paste the token; it is masked",
        (Locale::ZhCn, SetupStep::McpSecret) => "粘贴令牌（输入将掩码显示）",
        (_, SetupStep::Project) => "~/Documents/PrismVesicle/MyFirstProject",
        _ => "",
    }
}

fn page_title(step: SetupStep, locale: Locale) -> &'static str {
    match (locale, step) {
        (Locale::En, SetupStep::Welcome) => "Welcome",
        (Locale::En, SetupStep::ProviderProtocol) => "Choose the provider protocol",
        (Locale::En, SetupStep::BaseUrl) => "Connect a model provider",
        (Locale::En, SetupStep::ApiKey) => "Authenticate securely",
        (Locale::En, SetupStep::Discovering) => "Discovering models",
        (Locale::En, SetupStep::DiscoveryError) => "Model discovery needs attention",
        (Locale::En, SetupStep::Models) => "Choose available models",
        (Locale::En, SetupStep::AddModel) => "Add a model manually",
        (Locale::En, SetupStep::DefaultModel) => "Choose the default model",
        (Locale::En, SetupStep::TavilyChoice) => "Optional web research",
        (Locale::En, SetupStep::TavilyKey) => "Configure Tavily",
        (Locale::En, SetupStep::McpChoice) => "Optional MCP tools",
        (Locale::En, SetupStep::McpName) => "Name the MCP server",
        (Locale::En, SetupStep::McpUrl) => "Connect the MCP server",
        (Locale::En, SetupStep::McpAuth) => "MCP authentication",
        (Locale::En, SetupStep::McpHeader) => "Custom MCP header",
        (Locale::En, SetupStep::McpSecret) => "MCP secret",
        (Locale::En, SetupStep::McpEngines) => "Choose MCP Engines",
        (Locale::En, SetupStep::McpTesting) => "Testing MCP connection",
        (Locale::En, SetupStep::McpResult) => "MCP connection result",
        (Locale::En, SetupStep::McpMore) => "MCP configuration",
        (Locale::En, SetupStep::Permissions) => "Tool approval preference",
        (Locale::En, SetupStep::ProjectChoice) => "Optional first launch",
        (Locale::En, SetupStep::Project) => "Choose a one-time launch folder",
        (Locale::En, SetupStep::Review) => "Review and save",
        (Locale::En, SetupStep::Saving) => "Saving configuration",
        (Locale::En, SetupStep::Complete) => "Setup complete",
        (Locale::En, SetupStep::SaveError) => "Configuration was not saved",
        (Locale::ZhCn, SetupStep::Welcome) => "欢迎",
        (Locale::ZhCn, SetupStep::ProviderProtocol) => "选择服务商协议",
        (Locale::ZhCn, SetupStep::BaseUrl) => "连接模型服务商",
        (Locale::ZhCn, SetupStep::ApiKey) => "安全认证",
        (Locale::ZhCn, SetupStep::Discovering) => "正在发现模型",
        (Locale::ZhCn, SetupStep::DiscoveryError) => "模型发现需要处理",
        (Locale::ZhCn, SetupStep::Models) => "选择可用模型",
        (Locale::ZhCn, SetupStep::AddModel) => "手动添加模型",
        (Locale::ZhCn, SetupStep::DefaultModel) => "选择默认模型",
        (Locale::ZhCn, SetupStep::TavilyChoice) => "可选网页检索",
        (Locale::ZhCn, SetupStep::TavilyKey) => "配置 Tavily",
        (Locale::ZhCn, SetupStep::McpChoice) => "可选 MCP 工具",
        (Locale::ZhCn, SetupStep::McpName) => "命名 MCP 服务器",
        (Locale::ZhCn, SetupStep::McpUrl) => "连接 MCP 服务器",
        (Locale::ZhCn, SetupStep::McpAuth) => "MCP 认证方式",
        (Locale::ZhCn, SetupStep::McpHeader) => "自定义 MCP 请求头",
        (Locale::ZhCn, SetupStep::McpSecret) => "MCP 认证密钥",
        (Locale::ZhCn, SetupStep::McpEngines) => "选择 MCP 启用的引擎",
        (Locale::ZhCn, SetupStep::McpTesting) => "正在测试 MCP 连接",
        (Locale::ZhCn, SetupStep::McpResult) => "MCP 连接结果",
        (Locale::ZhCn, SetupStep::McpMore) => "MCP 配置",
        (Locale::ZhCn, SetupStep::Permissions) => "工具审批偏好",
        (Locale::ZhCn, SetupStep::ProjectChoice) => "可选首次启动",
        (Locale::ZhCn, SetupStep::Project) => "选择一次性启动文件夹",
        (Locale::ZhCn, SetupStep::Review) => "核对并保存",
        (Locale::ZhCn, SetupStep::Saving) => "正在保存配置",
        (Locale::ZhCn, SetupStep::Complete) => "配置完成",
        (Locale::ZhCn, SetupStep::SaveError) => "配置未能保存",
    }
}

fn page_description(step: SetupStep, locale: Locale) -> &'static str {
    match (locale, step) {
        (Locale::En, SetupStep::Welcome) => {
            "No YAML editing is required. Existing configuration is merged and backed up."
        }
        (Locale::En, SetupStep::Models) => {
            "The provider returned model ids. Select only the models you want Vesicle to offer."
        }
        (Locale::En, SetupStep::TavilyChoice) => {
            "Tavily enables web_search and related research tools. It is not required for the first conversation."
        }
        (Locale::En, SetupStep::McpChoice) => {
            "MCP servers add external tools. Each server can be limited to selected Prism Engines."
        }
        (Locale::En, SetupStep::Permissions) => {
            "Permission presets change approval friction; they never weaken path, process, or tool guards."
        }
        (Locale::En, SetupStep::ProjectChoice) => {
            "Vesicle never stores one global project. Optionally choose a folder for this first launch only."
        }
        (Locale::En, SetupStep::Complete) => {
            "Configuration validated successfully. Project selection remains local to each launch."
        }
        (Locale::En, _) => {
            "Follow the prompt below. Nothing is written until the final review step."
        }
        (Locale::ZhCn, SetupStep::Welcome) => "无需手动编辑 YAML，已有配置会自动合并并备份。",
        (Locale::ZhCn, SetupStep::Models) => {
            "服务商返回了模型列表，请仅勾选希望 Vesicle 提供的模型。"
        }
        (Locale::ZhCn, SetupStep::TavilyChoice) => {
            "Tavily 提供 web_search 等网页检索工具，首次对话并非必需。"
        }
        (Locale::ZhCn, SetupStep::McpChoice) => {
            "MCP 服务器用于扩展外部工具，每个服务器均可限定到指定的 Prism 引擎。"
        }
        (Locale::ZhCn, SetupStep::Permissions) => {
            "权限预设仅调整确认频率，绝不会削弱路径、进程或工具安全边界。"
        }
        (Locale::ZhCn, SetupStep::ProjectChoice) => {
            "Vesicle 绝不保存单一全局项目，可仅针对本次首次启动选择一个文件夹。"
        }
        (Locale::ZhCn, SetupStep::Complete) => "配置已通过校验。后续每次启动均由当前目录决定项目。",
        (Locale::ZhCn, _) => "请按下方提示操作；在最后确认步骤前不会写入任何文件。",
    }
}

fn inset_rect(area: Rect, pad_x: u16, pad_y: u16) -> Rect {
    let x = area.x.saturating_add(pad_x);
    let y = area.y.saturating_add(pad_y);
    let width = area.width.saturating_sub(pad_x.saturating_mul(2));
    let height = area.height.saturating_sub(pad_y.saturating_mul(2));
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn clip_text(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width < 8 {
        let mut out = String::new();
        let mut cols = 0;
        for ch in text.chars() {
            let w = display_width(&ch.to_string());
            if cols + w > max_width {
                break;
            }
            out.push(ch);
            cols += w;
        }
        return out;
    }
    truncate_line(text, max_width)
}

fn horizontal_input_window(text: &str, cursor_chars: usize, max_cols: usize) -> (String, usize) {
    if max_cols == 0 {
        return (String::new(), 0);
    }
    let chars: Vec<char> = text.chars().collect();
    let clamped_cursor = cursor_chars.min(chars.len());
    let char_widths: Vec<usize> = chars
        .iter()
        .map(|c| display_width(&c.to_string()))
        .collect();

    // Advance start so cursor fits inside [0, max_cols).
    let mut start = 0usize;
    let cursor_total_width: usize = char_widths[..clamped_cursor].iter().sum();
    if cursor_total_width >= max_cols {
        let mut width_from_start = cursor_total_width;
        while start < clamped_cursor && width_from_start >= max_cols {
            width_from_start = width_from_start.saturating_sub(char_widths[start]);
            start += 1;
        }
    }

    let mut visible = String::new();
    let mut used_cols = 0usize;
    let mut cursor_col = 0usize;
    for (idx, (&ch, &w)) in chars.iter().zip(char_widths.iter()).enumerate().skip(start) {
        if idx == clamped_cursor {
            cursor_col = used_cols;
        }
        if used_cols + w > max_cols {
            break;
        }
        visible.push(ch);
        used_cols += w;
    }
    if clamped_cursor >= chars.len() {
        cursor_col = used_cols;
    }
    (visible, cursor_col)
}

fn visible_window<T>(items: &[T], selected: usize, maximum: usize) -> (usize, &[T]) {
    if maximum == 0 || items.is_empty() {
        return (0, &[]);
    }
    if items.len() <= maximum {
        return (0, items);
    }
    let half = maximum / 2;
    let max_start = items.len() - maximum;
    let start = selected.saturating_sub(half).min(max_start);
    (start, &items[start..start + maximum])
}

fn status_looks_like_error(status: &str) -> bool {
    let lower = status.to_ascii_lowercase();
    lower.contains("failed") || lower.contains("required")
}
