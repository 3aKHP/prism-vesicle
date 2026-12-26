use std::fs;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tempfile::TempDir;
use vesicle_tui::theme::{DARK_PALETTE, LIGHT_PALETTE};
use vesicle_tui::workspace::{
    BufferPool, EDITOR_LRU_CAP, EditorBuffer, EditorStatusTone, ExternalEditOutcome,
    ImageDimensions, ImageFormat, OVERSIZED_BYTES, OpenBufferOutcome, PREVIEW_LINE_CAP,
    SaveOutcome, ShellPage, ViewMode, WorkspaceController, WorkspaceDialog, WorkspaceEntryKind,
    WorkspaceError, WorkspaceFilePreview, WorkspaceFocusRegion, WorkspaceMutation,
    WorkspaceRenderOptions, assert_project_relative_path, atomic_write_file, build_file_index,
    compute_find_matches, match_files, parse_image_metadata, read_file_preview, read_file_stamp,
    render_workspace_page, scan_directory,
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn release_key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Release,
        state: KeyEventState::NONE,
    }
}

fn type_str(controller: &mut WorkspaceController, text: &str) {
    for ch in text.chars() {
        controller.handle_key(key(KeyCode::Char(ch)));
    }
}

fn render_to_string(
    controller: &WorkspaceController,
    width: u16,
    height: u16,
    options: WorkspaceRenderOptions<'_>,
) -> (String, Option<(u16, u16)>) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut cursor = None;
    terminal
        .draw(|frame| {
            let res = render_workspace_page(controller, frame.area(), frame.buffer_mut(), options);
            cursor = res.cursor;
        })
        .expect("draw workspace page");
    let buf = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    (out, cursor)
}

fn setup_project() -> TempDir {
    let dir = TempDir::new().expect("temp project");
    let root = dir.path();
    fs::create_dir_all(root.join("workspace/cards")).unwrap();
    fs::create_dir_all(root.join("novels")).unwrap();
    fs::create_dir_all(root.join(".vesicle")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();

    fs::write(
        root.join("workspace/cards/mira.md"),
        "# Mira\n\n~~struck~~ and ~literal~\n",
    )
    .unwrap();
    fs::write(root.join("novels/draft.md"), "# Draft\n\nBody.\n").unwrap();
    fs::write(root.join("notes.txt"), "line one\nline two\nline three\n").unwrap();
    fs::write(root.join(".hidden.md"), "secret\n").unwrap();
    fs::write(root.join(".vesicle/state.json"), "{}\n").unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "export {};\n").unwrap();
    dir
}

#[test]
fn path_guard_rejects_escapes_absolute_windows_and_nul_and_normalizes_separators() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let norm = assert_project_relative_path(root, r"workspace\cards\..\notes.txt").unwrap();
    assert_eq!(norm.rel_path, "workspace/notes.txt");
    assert_eq!(norm.abs_path, root.join("workspace").join("notes.txt"));

    for bad in [
        "",
        ".",
        "./",
        "a\0b",
        "/etc/passwd",
        "//server/share/file.txt",
        r"\\server\share\file.txt",
        r"C:\Windows\win.ini",
        "C:/Windows/win.ini",
        "C:drive-relative.txt",
        "sub/D:secret.txt",
        "sub/C:/Windows/win.ini",
        "../outside.txt",
        "workspace/../../outside.txt",
    ] {
        assert!(
            assert_project_relative_path(root, bad).is_err(),
            "expected path guard to reject {bad:?}"
        );
    }

    // Cross-platform atomic_write_file path guard & build_file_index cap checks.
    assert!(matches!(
        atomic_write_file(root, "sub/D:secret.txt", "blocked"),
        Err(WorkspaceError::AbsolutePath(_))
    ));
    fs::create_dir_all(root.join("a")).unwrap();
    fs::write(root.join("a/one.txt"), "1").unwrap();
    fs::write(root.join("a/two.txt"), "2").unwrap();
    assert_eq!(build_file_index(root, false, 1).len(), 1);

    // scan_directory with a trailing slash normalizes child rel_path without double slashes.
    let scanned = scan_directory(root, "a/", false).unwrap();
    assert!(scanned.iter().any(|n| n.rel_path == "a/one.txt"));
    assert!(!scanned.iter().any(|n| n.rel_path.contains("//")));
}

#[test]
fn lazy_tree_hidden_toggle_refresh_and_locate_path_contract() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    assert_eq!(ctrl.active_page(), ShellPage::Chat);

    ctrl.open_workspace_target(None).unwrap();
    assert_eq!(ctrl.active_page(), ShellPage::Workspace);

    // Lazy root scan: depth 0 only, dirs before files, hidden entries excluded.
    assert!(ctrl.tree.rows().iter().all(|row| row.depth == 0));
    let names: Vec<&str> = ctrl
        .tree
        .rows()
        .iter()
        .map(|row| row.node.name.as_str())
        .collect();
    assert!(names.contains(&"novels"));
    assert!(names.contains(&"workspace"));
    assert!(names.contains(&"notes.txt"));
    assert!(!names.contains(&".hidden.md"));
    assert!(!names.contains(&".vesicle"));
    assert!(!names.contains(&".git"));
    assert!(!names.contains(&"node_modules"));
    let novels_pos = names.iter().position(|&n| n == "novels").unwrap();
    let notes_pos = names.iter().position(|&n| n == "notes.txt").unwrap();
    assert!(novels_pos < notes_pos, "directories must sort before files");

    // `.` toggles hidden entries on and off.
    ctrl.handle_key(key(KeyCode::Char('.')));
    assert!(ctrl.tree.show_hidden());
    assert!(ctrl.tree.rows().iter().any(|r| r.node.name == ".hidden.md"));
    assert!(ctrl.tree.rows().iter().any(|r| r.node.name == ".vesicle"));
    ctrl.handle_key(key(KeyCode::Char('.')));
    assert!(!ctrl.tree.show_hidden());
    assert!(!ctrl.tree.rows().iter().any(|r| r.node.name == ".hidden.md"));

    // Explicit refresh picks up files written after initial load.
    fs::write(dir.path().join("fresh.txt"), "brand new\n").unwrap();
    assert!(!ctrl.tree.rows().iter().any(|r| r.node.name == "fresh.txt"));
    ctrl.handle_key(key(KeyCode::Char('r')));
    assert!(ctrl.tree.rows().iter().any(|r| r.node.name == "fresh.txt"));
    assert!(
        ctrl.tree
            .quick_open
            .file_index()
            .iter()
            .any(|p| p == "fresh.txt")
    );

    // locate_path expands ancestor dirs and opens files (/workspace [path] & /artifact).
    assert_eq!(ctrl.open_workspace_target(Some("../escape")).unwrap(), None);
    assert_eq!(
        ctrl.open_workspace_target(Some("workspace/cards/mira.md"))
            .unwrap(),
        Some(WorkspaceEntryKind::File)
    );
    assert!(
        ctrl.tree
            .rows()
            .iter()
            .any(|r| r.node.rel_path == "workspace/cards/mira.md" && r.depth == 2)
    );
    assert_eq!(
        ctrl.open_file().map(WorkspaceFilePreview::path),
        Some("workspace/cards/mira.md")
    );
    assert_eq!(ctrl.view_mode(), ViewMode::Preview);
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Editor);
}

#[cfg(unix)]
#[test]
fn symlinks_are_metadata_only_never_traversed_and_never_written_through() {
    use std::os::unix::fs::symlink;

    let project = setup_project();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("secret.txt"), "TOP SECRET OUTSIDE").unwrap();
    fs::create_dir_all(outside.path().join("ext_dir")).unwrap();
    fs::write(outside.path().join("ext_dir/leak.md"), "LEAKED").unwrap();

    symlink(
        outside.path().join("secret.txt"),
        project.path().join("link.txt"),
    )
    .unwrap();
    symlink(
        outside.path().join("ext_dir"),
        project.path().join("linked_dir"),
    )
    .unwrap();

    // Tree represents symlinked dir as metadata-only file, never expands it.
    let mut ctrl = WorkspaceController::new(project.path());
    ctrl.open_workspace_target(None).unwrap();
    let dir_link_row = ctrl
        .tree
        .rows()
        .iter()
        .find(|r| r.node.name == "linked_dir")
        .expect("linked_dir visible in tree");
    assert!(dir_link_row.node.symlink);
    assert_eq!(dir_link_row.node.kind, WorkspaceEntryKind::File);

    // Quick Open index NEVER traverses symlinked directories or leaks outside targets.
    let index = build_file_index(project.path(), true, 2000);
    assert!(
        !index.iter().any(|p| p.contains("leak.md")),
        "symlinked directory contents must never be indexed: {index:?}"
    );

    // Previewing a symlink returns metadata-only Symlink without reading target contents.
    let preview = read_file_preview(project.path(), "link.txt").expect("symlink preview");
    assert!(matches!(preview, WorkspaceFilePreview::Symlink { .. }));
    assert!(!preview.is_editable());
    assert!(preview.content().is_none());
    assert!(read_file_stamp(project.path(), "link.txt").is_none());

    // Atomic write refuses both direct symlink target and symlinked parent directory.
    assert!(matches!(
        atomic_write_file(project.path(), "link.txt", "pwned"),
        Err(WorkspaceError::SymlinkForbidden(_))
    ));
    assert!(matches!(
        atomic_write_file(project.path(), "linked_dir/new.txt", "pwned"),
        Err(WorkspaceError::SymlinkForbidden(_))
    ));
    assert_eq!(
        fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
        "TOP SECRET OUTSIDE"
    );
}

#[test]
fn viewer_enforces_512kib_utf8_safe_cap_2000_line_cap_binary_and_image_metadata() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // 1. >512 KiB file with 3-byte CJK chars crossing the exact 512 KiB boundary.
    let mut big_utf8 = String::from("a"); // 1-byte offset so 3-byte CJK straddles 524,288
    while big_utf8.len() <= (OVERSIZED_BYTES as usize) + 128 {
        big_utf8.push_str("中文测试");
    }
    fs::write(root.join("oversized.txt"), &big_utf8).unwrap();
    let preview = read_file_preview(root, "oversized.txt").expect("oversized preview");
    match &preview {
        WorkspaceFilePreview::Text {
            truncated,
            oversized,
            byte_len,
            content,
            ..
        } => {
            assert!(*truncated);
            assert!(*oversized);
            assert!(*byte_len > OVERSIZED_BYTES);
            assert!(content.len() <= OVERSIZED_BYTES as usize);
            assert!(!preview.is_editable());
        }
        other => panic!("expected Text preview for oversized UTF-8, got {other:?}"),
    }

    // 2. >2,000 lines file within 512 KiB is capped at 2,000 lines and read-only.
    let many_lines = (1..=2500)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("many.txt"), many_lines).unwrap();
    let preview = read_file_preview(root, "many.txt").expect("many-lines preview");
    match &preview {
        WorkspaceFilePreview::Text {
            lines,
            line_count,
            truncated,
            oversized,
            ..
        } => {
            assert_eq!(lines.len(), PREVIEW_LINE_CAP);
            assert_eq!(*line_count, PREVIEW_LINE_CAP);
            assert!(*truncated);
            assert!(!*oversized);
            assert!(!preview.is_editable());
        }
        other => panic!("expected truncated Text preview, got {other:?}"),
    }

    // 3. NUL-byte and invalid UTF-8 reclassify cleanly as Binary.
    fs::write(root.join("nul.txt"), b"hello\0world").unwrap();
    fs::write(root.join("bad_utf8.txt"), [0xff, 0xfe, 0x80, 0x81]).unwrap();
    assert!(matches!(
        read_file_preview(root, "nul.txt"),
        Some(WorkspaceFilePreview::Binary { .. })
    ));
    assert!(matches!(
        read_file_preview(root, "bad_utf8.txt"),
        Some(WorkspaceFilePreview::Binary { .. })
    ));

    // 4. Image headers (PNG 640x480, GIF 32x16) parse metadata cleanly.
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&640u32.to_be_bytes());
    png.extend_from_slice(&480u32.to_be_bytes());
    fs::write(root.join("banner.png"), &png).unwrap();
    assert_eq!(
        read_file_preview(root, "banner.png"),
        Some(WorkspaceFilePreview::Image {
            path: "banner.png".to_owned(),
            format: ImageFormat::Png,
            byte_len: png.len() as u64,
            dimensions: Some(ImageDimensions {
                width: 640,
                height: 480
            }),
            readonly: false,
        })
    );

    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&32u16.to_le_bytes());
    gif.extend_from_slice(&16u16.to_le_bytes());
    fs::write(root.join("icon.gif"), &gif).unwrap();
    assert_eq!(
        read_file_preview(root, "icon.gif"),
        Some(WorkspaceFilePreview::Image {
            path: "icon.gif".to_owned(),
            format: ImageFormat::Gif,
            byte_len: gif.len() as u64,
            dimensions: Some(ImageDimensions {
                width: 32,
                height: 16
            }),
            readonly: false,
        })
    );
}

#[test]
fn quick_open_fuzzy_ranking_and_keyboard_flow() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(None).unwrap();

    // Basename-prefix match ranks first.
    let hits = match_files(ctrl.tree.quick_open.file_index(), "mira", 10);
    assert_eq!(
        hits.first().map(String::as_str),
        Some("workspace/cards/mira.md")
    );

    // Ctrl+P opens overlay, typing filters (even vim letters j/k/h/l!), Enter opens.
    assert!(ctrl.handle_key(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL)));
    assert!(ctrl.tree.quick_open.active);
    type_str(&mut ctrl, "mira");
    assert_eq!(ctrl.tree.quick_open.query, "mira");
    ctrl.handle_key(key(KeyCode::Backspace));
    assert_eq!(ctrl.tree.quick_open.query, "mir");
    assert!(ctrl.handle_key(key(KeyCode::Enter)));
    assert!(!ctrl.tree.quick_open.active);
    assert_eq!(
        ctrl.open_file().map(WorkspaceFilePreview::path),
        Some("workspace/cards/mira.md")
    );

    // Esc closes without altering open file.
    ctrl.handle_key(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL));
    type_str(&mut ctrl, "notes");
    ctrl.handle_key(key(KeyCode::Esc));
    assert!(!ctrl.tree.quick_open.active);
    assert_eq!(
        ctrl.open_file().map(WorkspaceFilePreview::path),
        Some("workspace/cards/mira.md")
    );
}

#[test]
fn three_region_focus_vim_isolation_windows_release_and_paste_blocking() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(None).unwrap();
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Tree);

    // Windows KeyEventKind::Release is always ignored cleanly.
    assert!(!ctrl.handle_key(release_key(KeyCode::Char('j'), KeyModifiers::NONE)));
    assert_eq!(ctrl.tree.selected_index(), 0);
    assert!(!ctrl.handle_key(release_key(KeyCode::F(6), KeyModifiers::NONE)));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Tree);

    // Vim j/k navigates tree; paste is BLOCKED on tree (never leaks to composer!).
    ctrl.handle_key(key(KeyCode::Char('j')));
    assert_eq!(ctrl.tree.selected_index(), 1);
    ctrl.handle_key(key(KeyCode::Char('k')));
    assert_eq!(ctrl.tree.selected_index(), 0);
    assert!(
        ctrl.handle_paste("must not leak"),
        "paste on Tree must be blocked (consumed=true)"
    );

    // Without an open file, F6 skips Editor: Tree -> Composer -> Tree.
    ctrl.handle_key(key(KeyCode::F(6)));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Composer);
    // Composer focus lets keys & paste fall through (false).
    assert!(!ctrl.handle_key(key(KeyCode::Char('x'))));
    assert!(!ctrl.handle_paste("composer paste ok"));
    ctrl.handle_key(key_mod(KeyCode::F(6), KeyModifiers::SHIFT));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Tree);

    // Open Markdown: Preview mode -> paste is BLOCKED (read-only viewer), m -> editable Source.
    assert!(ctrl.open_path("workspace/cards/mira.md"));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Editor);
    assert_eq!(ctrl.view_mode(), ViewMode::Preview);
    assert!(!ctrl.is_editing());
    assert!(
        ctrl.handle_paste("blocked in preview"),
        "paste in read-only preview must be blocked"
    );

    // Enter editable source via `m`. Now vim keys type literally and paste inserts!
    ctrl.handle_key(key(KeyCode::Char('m')));
    assert_eq!(ctrl.view_mode(), ViewMode::Source);
    assert!(ctrl.is_editing());
    assert!(ctrl.editable_source_paste_active());

    // Release event on editable buffer does NOT type.
    assert!(!ctrl.handle_key(release_key(KeyCode::Char('j'), KeyModifiers::NONE)));
    assert_eq!(
        ctrl.buffers.active_buffer().unwrap().content(),
        "# Mira\n\n~~struck~~ and ~literal~\n"
    );

    // Typing `hjkl` types characters into the buffer (NOT vim arrows).
    type_str(&mut ctrl, "hjkl");
    assert!(
        ctrl.buffers
            .active_buffer()
            .unwrap()
            .content()
            .starts_with("hjkl# Mira")
    );

    // Undo all 4 chars returns to clean, then Esc unwinds Source -> Preview -> Tree -> Composer.
    for _ in 0..4 {
        ctrl.handle_key(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
    }
    assert!(!ctrl.buffers.is_dirty("workspace/cards/mira.md"));

    ctrl.handle_key(key(KeyCode::Esc));
    assert_eq!(ctrl.view_mode(), ViewMode::Preview);
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Editor);
    ctrl.handle_key(key(KeyCode::Esc));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Tree);
    ctrl.handle_key(key(KeyCode::Esc));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Composer);

    // With an open file, F6 cycles all three regions: Composer -> Tree -> Editor -> Composer.
    ctrl.handle_key(key(KeyCode::F(6)));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Tree);
    ctrl.handle_key(key(KeyCode::F(6)));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Editor);
    ctrl.handle_key(key(KeyCode::F(6)));
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Composer);
}

#[test]
fn b3_grapheme_safe_cjk_combining_zwj_soft_wrap_and_single_undo_paste() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("unicode.txt");
    fs::write(&path, "你好e\u{0301}👨‍👩‍👧‍👦end").unwrap();
    let stamp = read_file_stamp(dir.path(), "unicode.txt").unwrap();

    let mut buf = EditorBuffer::new(
        "unicode.txt".to_owned(),
        "你好e\u{0301}👨‍👩‍👧‍👦end".to_owned(),
        stamp,
    );

    // Step across each grapheme cluster cleanly without ever splitting mid-cluster.
    buf.move_right(); // past '你'
    assert_eq!(buf.cursor(), "你".len());
    buf.move_right(); // past '好'
    assert_eq!(buf.cursor(), "你好".len());
    buf.move_right(); // past 'e\u{0301}' (combining sequence)
    assert_eq!(buf.cursor(), "你好e\u{0301}".len());
    buf.move_right(); // past '👨‍👩‍👧‍👦' (ZWJ family emoji)
    assert_eq!(buf.cursor(), "你好e\u{0301}👨‍👩‍👧‍👦".len());

    // Backspace deletes the ENTIRE ZWJ emoji in one step, leaving valid UTF-8.
    buf.backspace();
    assert_eq!(buf.content(), "你好e\u{0301}end");
    assert!(buf.is_dirty());

    // Undo restores the ZWJ emoji and returns dirty == false!
    assert!(buf.undo());
    assert_eq!(buf.content(), "你好e\u{0301}👨‍👩‍👧‍👦end");
    assert!(!buf.is_dirty());

    // Single-undo bracketed paste normalizes CRLF and undoes in one step.
    buf.move_end();
    buf.paste_text("\r\n第二行\r\n第三行");
    assert_eq!(buf.content(), "你好e\u{0301}👨‍👩‍👧‍👦end\n第二行\n第三行");
    assert!(buf.is_dirty());
    assert!(buf.undo());
    assert_eq!(buf.content(), "你好e\u{0301}👨‍👩‍👧‍👦end");
    assert!(!buf.is_dirty());
    assert!(buf.redo());
    assert_eq!(buf.content(), "你好e\u{0301}👨‍👩‍👧‍👦end\n第二行\n第三行");

    // Soft-wrap visual Up/Down across wide CJK wrapped line (width 6 = 3 CJK chars/row).
    let mut wrap_buf = EditorBuffer::new("wrap.txt".to_owned(), "甲乙丙丁戊己".to_owned(), stamp);
    wrap_buf.move_right(); // col 2 ('乙')
    assert_eq!(wrap_buf.cursor(), "甲".len());
    wrap_buf.move_vertical(1, 6); // moves onto second visual row ('戊' at col 2)
    assert_eq!(wrap_buf.cursor(), "甲乙丙丁".len());
    wrap_buf.move_vertical(-1, 6); // back up to '乙'
    assert_eq!(wrap_buf.cursor(), "甲".len());
}

#[test]
fn b3_find_case_insensitive_goto_atomic_save_and_dc3_save() {
    let dir = setup_project();
    fs::write(
        dir.path().join("search.txt"),
        "Alpha beta\nALPHA gamma\nalpha delta\nline 4\nline 5\n",
    )
    .unwrap();

    // Case-insensitive match helper check.
    let offsets = compute_find_matches("Alpha ALPHA alpha", "alpha");
    assert_eq!(offsets, vec![(0, 5), (6, 11), (12, 17)]);

    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("search.txt")).unwrap();
    assert!(ctrl.is_editing());

    // Ctrl+F find incremental, next, prev, Esc.
    ctrl.handle_key(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(ctrl.buffers.find.active);
    type_str(&mut ctrl, "alpha");
    assert_eq!(ctrl.buffers.find.matches.len(), 3);
    assert_eq!(ctrl.buffers.find.match_index, Some(0));
    ctrl.handle_key(key(KeyCode::Enter));
    assert_eq!(ctrl.buffers.find.match_index, Some(1));
    assert_eq!(ctrl.buffers.active_buffer().unwrap().cursor_line_col().0, 1);
    ctrl.handle_key(key_mod(KeyCode::Enter, KeyModifiers::SHIFT));
    assert_eq!(ctrl.buffers.find.match_index, Some(0));
    ctrl.handle_key(key(KeyCode::Esc));
    assert!(!ctrl.buffers.find.active);

    // Ctrl+G 1-indexed goto line 4 -> 0-indexed line 3.
    ctrl.handle_key(key_mod(KeyCode::Char('g'), KeyModifiers::CONTROL));
    type_str(&mut ctrl, "4");
    ctrl.handle_key(key(KeyCode::Enter));
    assert!(!ctrl.buffers.goto.active);
    assert_eq!(ctrl.buffers.active_buffer().unwrap().cursor_line_col().0, 3);

    // Edit and save atomically via Ctrl+S, then edit and save via raw DC3 byte (0x13).
    type_str(&mut ctrl, ">>");
    assert!(ctrl.buffers.is_dirty("search.txt"));
    ctrl.handle_key(key_mod(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(!ctrl.buffers.is_dirty("search.txt"));
    assert_eq!(ctrl.status_tone(), EditorStatusTone::Success);
    assert!(
        fs::read_to_string(dir.path().join("search.txt"))
            .unwrap()
            .contains(">>line 4")
    );

    // Raw DC3 (0x13) dual-encoding save.
    type_str(&mut ctrl, "!");
    assert!(ctrl.buffers.is_dirty("search.txt"));
    ctrl.handle_key(key(KeyCode::Char('\x13')));
    assert!(!ctrl.buffers.is_dirty("search.txt"));
    assert!(
        fs::read_to_string(dir.path().join("search.txt"))
            .unwrap()
            .contains(">>!line 4")
    );

    // Verify no leftover temp files remain in project root.
    let leftover: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
}

#[test]
fn b3_external_modification_inode_detection_overwrite_save_as_reload_and_dirty_close() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("notes.txt")).unwrap();

    // Edit locally.
    type_str(&mut ctrl, "LOCAL ");
    assert!(ctrl.buffers.is_dirty("notes.txt"));

    // Simulate external atomic replacement (changes inode on Unix AND size/mtime).
    let replacement = dir.path().join("notes.replacement");
    fs::write(&replacement, "EXTERNAL VERSION ON DISK\n").unwrap();
    fs::rename(&replacement, dir.path().join("notes.txt")).unwrap();

    // Ctrl+S refuses silent overwrite and opens OverwriteConfirm.
    ctrl.handle_key(key_mod(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert_eq!(
        ctrl.dialog(),
        Some(&WorkspaceDialog::OverwriteConfirm {
            path: "notes.txt".to_owned()
        })
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        "EXTERNAL VERSION ON DISK\n"
    );

    // `c` cancels keeping external disk file intact; `o` force-overwrites.
    ctrl.handle_key(key(KeyCode::Char('c')));
    assert!(ctrl.dialog().is_none());
    ctrl.handle_key(key_mod(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(matches!(
        ctrl.dialog(),
        Some(WorkspaceDialog::OverwriteConfirm { .. })
    ));
    ctrl.handle_key(key(KeyCode::Char('o')));
    assert!(ctrl.dialog().is_none());
    assert!(!ctrl.buffers.is_dirty("notes.txt"));
    assert!(
        fs::read_to_string(dir.path().join("notes.txt"))
            .unwrap()
            .starts_with("LOCAL ")
    );

    // Save As onto an existing file opens SaveAsOverwrite confirm; `o` overwrites.
    fs::write(dir.path().join("target.txt"), "existing\n").unwrap();
    ctrl.handle_key(key_mod(
        KeyCode::Char('S'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert!(ctrl.buffers.save_as.active);
    type_str(&mut ctrl, "target.txt");
    ctrl.handle_key(key(KeyCode::Enter));
    assert_eq!(
        ctrl.dialog(),
        Some(&WorkspaceDialog::SaveAsOverwrite {
            target: "target.txt".to_owned()
        })
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("target.txt")).unwrap(),
        "existing\n"
    );
    ctrl.handle_key(key(KeyCode::Char('o')));
    assert!(ctrl.dialog().is_none());
    assert_eq!(ctrl.buffers.active_path(), Some("target.txt"));
    assert!(
        fs::read_to_string(dir.path().join("target.txt"))
            .unwrap()
            .starts_with("LOCAL ")
    );

    // Reload (`Ctrl+R`) on dirty buffer raises ReloadConfirm; `y` reloads & keeps 1-step undo.
    type_str(&mut ctrl, "TEMP ");
    assert!(ctrl.buffers.is_dirty("target.txt"));
    fs::write(dir.path().join("target.txt"), "RELOADED FROM DISK\n").unwrap();
    ctrl.handle_key(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_eq!(
        ctrl.dialog(),
        Some(&WorkspaceDialog::ReloadConfirm {
            path: "target.txt".to_owned()
        })
    );
    ctrl.handle_key(key(KeyCode::Char('y')));
    assert!(ctrl.dialog().is_none());
    assert!(!ctrl.buffers.is_dirty("target.txt"));
    assert_eq!(
        ctrl.buffers.active_buffer().unwrap().content(),
        "RELOADED FROM DISK\n"
    );
    // One undo recovers local pre-reload text!
    assert!(ctrl.buffers.active_buffer_mut().unwrap().undo());
    assert!(
        ctrl.buffers
            .active_buffer()
            .unwrap()
            .content()
            .starts_with("TEMP LOCAL ")
    );

    // Dirty-on-close: Esc opens DirtyConfirm; `n` discards and returns to tree.
    ctrl.handle_key(key(KeyCode::Esc));
    assert_eq!(
        ctrl.dialog(),
        Some(&WorkspaceDialog::DirtyConfirm {
            path: "target.txt".to_owned()
        })
    );
    ctrl.handle_key(key(KeyCode::Char('n')));
    assert!(ctrl.dialog().is_none());
    assert!(ctrl.open_file().is_none());
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Tree);
    assert_eq!(
        fs::read_to_string(dir.path().join("target.txt")).unwrap(),
        "RELOADED FROM DISK\n"
    );
}

#[test]
fn eight_buffer_lru_evicts_clean_victim_and_guards_all_dirty_eviction() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for i in 1..=9 {
        fs::write(root.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
    }

    let mut ctrl = WorkspaceController::new(root);
    ctrl.open_workspace_target(None).unwrap();

    // Open and dirty all 8 buffers.
    for i in 1..=EDITOR_LRU_CAP {
        let name = format!("f{i}.txt");
        assert!(ctrl.open_path(&name));
        type_str(&mut ctrl, "X");
        assert!(ctrl.buffers.is_dirty(&name));
    }
    assert_eq!(ctrl.buffers.order().len(), EDITOR_LRU_CAP);

    // Opening 9th file when ALL 8 are dirty refuses silent eviction & enters DirtyEvictConfirm!
    assert!(ctrl.open_path("f9.txt"));
    assert_eq!(ctrl.buffers.order().len(), EDITOR_LRU_CAP);
    assert!(ctrl.buffers.buffer("f9.txt").is_none());
    assert_eq!(
        ctrl.dialog(),
        Some(&WorkspaceDialog::DirtyEvictConfirm {
            incoming_path: "f9.txt".to_owned(),
            candidate_path: "f1.txt".to_owned(),
        })
    );

    // Cancel keeps f9 in read-only viewer and preserves all 8 dirty buffers untouched!
    ctrl.handle_key(key(KeyCode::Char('c')));
    assert!(ctrl.dialog().is_none());
    assert!(!ctrl.is_editing());
    assert_eq!(ctrl.buffers.order().len(), EDITOR_LRU_CAP);
    assert!(ctrl.buffers.is_dirty("f1.txt"));

    // Clean f3 (undo its edit) -> opening f9 now silently evicts ONLY the clean victim f3!
    ctrl.buffers.buffer_mut("f3.txt").unwrap().undo();
    assert!(!ctrl.buffers.is_dirty("f3.txt"));
    assert!(ctrl.open_path("f9.txt"));
    assert!(ctrl.dialog().is_none());
    assert!(ctrl.is_editing());
    assert_eq!(ctrl.buffers.active_path(), Some("f9.txt"));
    assert_eq!(ctrl.buffers.order().len(), EDITOR_LRU_CAP);
    assert!(ctrl.buffers.buffer("f3.txt").is_none());
    assert!(ctrl.buffers.is_dirty("f1.txt"));

    // Now dirty f9 so all 8 are dirty again, create f10, and confirm `s` (save LRU & open)!
    type_str(&mut ctrl, "Y");
    fs::write(root.join("f10.txt"), "file 10\n").unwrap();
    assert!(ctrl.open_path("f10.txt"));
    assert_eq!(
        ctrl.dialog(),
        Some(&WorkspaceDialog::DirtyEvictConfirm {
            incoming_path: "f10.txt".to_owned(),
            candidate_path: "f1.txt".to_owned(),
        })
    );
    ctrl.handle_key(key(KeyCode::Char('s')));
    assert!(ctrl.dialog().is_none());
    assert_eq!(ctrl.buffers.active_path(), Some("f10.txt"));
    assert!(ctrl.is_editing());
    // f1.txt was atomically saved before eviction!
    assert_eq!(
        fs::read_to_string(root.join("f1.txt")).unwrap(),
        "Xfile 1\n"
    );
}

#[test]
fn buffer_rekey_and_external_reconciliation_preserve_invariants() {
    let dir = setup_project();
    let mut pool = BufferPool::new(dir.path().to_path_buf());

    assert_eq!(pool.open("notes.txt"), OpenBufferOutcome::Opened);
    pool.active_buffer_mut().unwrap().insert_str("EDITED ");
    assert!(pool.is_dirty("notes.txt"));

    assert_eq!(
        pool.open("workspace/cards/mira.md"),
        OpenBufferOutcome::Opened
    );

    // Rekey dirty notes.txt onto already-open mira.md: closes stale target first, no duplicate!
    assert!(pool.rekey_buffer("notes.txt", "workspace/cards/mira.md"));
    assert_eq!(
        pool.order()
            .iter()
            .filter(|p| p.as_str() == "workspace/cards/mira.md")
            .count(),
        1
    );
    assert!(pool.is_dirty("workspace/cards/mira.md"));
    assert!(pool.buffer("notes.txt").is_none());
    assert!(
        pool.buffer("workspace/cards/mira.md")
            .unwrap()
            .content()
            .starts_with("EDITED ")
    );

    // Controller apply_mutation updates tree, buffer, and open_file together.
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("notes.txt")).unwrap();
    type_str(&mut ctrl, "RENAMED ");
    fs::rename(
        dir.path().join("notes.txt"),
        dir.path().join("notes_renamed.txt"),
    )
    .unwrap();
    ctrl.apply_mutation(&WorkspaceMutation::Moved {
        source: "notes.txt".to_owned(),
        target: "notes_renamed.txt".to_owned(),
    })
    .unwrap();
    assert_eq!(
        ctrl.open_file().map(WorkspaceFilePreview::path),
        Some("notes_renamed.txt")
    );
    assert_eq!(ctrl.buffers.active_path(), Some("notes_renamed.txt"));
    assert!(ctrl.buffers.is_dirty("notes_renamed.txt"));

    // External reconciliation classifies unchanged, modified, removed, not-resident.
    let save_res = ctrl.buffers.save_active();
    assert!(matches!(save_res, SaveOutcome::Saved { .. }));
    assert_eq!(
        ctrl.reconcile_external_change("notes_renamed.txt"),
        ExternalEditOutcome::Unchanged
    );
    let tmp = dir.path().join("ext.tmp");
    fs::write(&tmp, "EXT EDIT\n").unwrap();
    fs::rename(&tmp, dir.path().join("notes_renamed.txt")).unwrap();
    assert_eq!(
        ctrl.reconcile_external_change("notes_renamed.txt"),
        ExternalEditOutcome::Modified
    );
    assert_eq!(
        ctrl.buffers.active_buffer().unwrap().content(),
        "EXT EDIT\n"
    );
    fs::remove_file(dir.path().join("notes_renamed.txt")).unwrap();
    assert_eq!(
        ctrl.reconcile_external_change("notes_renamed.txt"),
        ExternalEditOutcome::Removed
    );
    assert!(ctrl.open_file().is_none());
    assert_eq!(
        ctrl.reconcile_external_change("novels/draft.md"),
        ExternalEditOutcome::NotResident
    );
}

#[test]
fn test_backend_renders_80x24_and_140x40_split_editor_quick_open_and_pending_strip() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("notes.txt")).unwrap();

    // 140x40 wide layout shows both Files tree and editable source + cursor + pending strip.
    let mut wide_opts = WorkspaceRenderOptions::new(&DARK_PALETTE);
    wide_opts.pending_strip = Some("Pending permission on Chat — press Ctrl+O to respond");
    let (wide_frame, wide_cursor) = render_to_string(&ctrl, 140, 40, wide_opts);
    assert!(wide_frame.contains("Files"), "wide layout must show tree");
    assert!(wide_frame.contains("notes.txt"));
    assert!(wide_frame.contains("line one"));
    assert!(wide_frame.contains("Ctrl+S save"));
    assert!(wide_frame.contains("Pending permission on Chat"));
    assert!(wide_cursor.is_some(), "focused editor must report cursor");

    // 80x24 compact layout focuses the active editor cleanly in Light palette too.
    let mut compact_opts = WorkspaceRenderOptions::new(&LIGHT_PALETTE);
    compact_opts.pending_strip = Some("Pending gate — Ctrl+O");
    let (compact_frame, compact_cursor) = render_to_string(&ctrl, 80, 24, compact_opts);
    assert!(compact_frame.contains("notes.txt"));
    assert!(compact_frame.contains("line one"));
    assert!(compact_frame.contains("Pending gate"));
    assert!(compact_cursor.is_some());

    // Open Ctrl+P Quick Open overlay and verify it renders and suppresses editor cursor.
    ctrl.handle_key(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL));
    type_str(&mut ctrl, "mira");
    let (qo_frame, qo_cursor) =
        render_to_string(&ctrl, 140, 40, WorkspaceRenderOptions::new(&DARK_PALETTE));
    assert!(qo_frame.contains("Quick Open"));
    assert!(qo_frame.contains("workspace/cards/mira.md"));
    assert!(qo_cursor.is_none());

    // Markdown preview renders styled Markdown rather than numbered source lines.
    ctrl.handle_key(key(KeyCode::Enter));
    let (md_frame, md_cursor) =
        render_to_string(&ctrl, 140, 40, WorkspaceRenderOptions::new(&DARK_PALETTE));
    assert!(md_frame.contains("md · preview"));
    assert!(md_frame.contains("Mira"));
    assert!(md_frame.contains("~literal~"));
    assert!(md_cursor.is_none());

    // Tiny degenerate area never panics.
    let _ = render_to_string(&ctrl, 0, 0, WorkspaceRenderOptions::new(&DARK_PALETTE));
    let _ = render_to_string(&ctrl, 12, 4, WorkspaceRenderOptions::new(&DARK_PALETTE));
}

#[cfg(unix)]
#[test]
fn file_stamp_changes_on_atomic_replace_even_when_size_is_identical() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("same_size.txt");
    fs::write(&target, "aaaa").unwrap();
    let stamp1 = read_file_stamp(dir.path(), "same_size.txt").unwrap();

    let tmp = dir.path().join("same_size.new");
    fs::write(&tmp, "bbbb").unwrap();
    fs::rename(&tmp, &target).unwrap();
    let stamp2 = read_file_stamp(dir.path(), "same_size.txt").unwrap();

    assert_ne!(
        stamp1.inode_identity, stamp2.inode_identity,
        "Unix inode identity must detect atomic rename replacement"
    );
}

#[test]
fn altgr_symbols_insert_in_editor_and_bars_while_ctrl_alt_letters_pass_through() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("notes.txt")).unwrap();
    assert!(ctrl.is_editing());

    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
    for sym in ['\\', '@', '{', '}'] {
        assert!(
            ctrl.handle_key(key_mod(KeyCode::Char(sym), altgr)),
            "AltGr symbol {sym:?} must be accepted by B3 editor"
        );
    }
    assert!(
        ctrl.buffers
            .active_buffer()
            .unwrap()
            .content()
            .starts_with(r"\@{}line one")
    );

    // Ctrl+Alt+S (Stage toggle shortcut) must NOT be swallowed by B3 editor.
    assert!(
        !ctrl.handle_key(key_mod(KeyCode::Char('s'), altgr)),
        "Ctrl+Alt+S must pass through so App can route Stage toggle"
    );

    // AltGr also works in Find, Save As, and Quick Open bars.
    ctrl.handle_key(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(ctrl.handle_key(key_mod(KeyCode::Char('@'), altgr)));
    assert_eq!(ctrl.buffers.find.query, "@");
    ctrl.handle_key(key(KeyCode::Esc));

    ctrl.handle_key(key_mod(
        KeyCode::Char('S'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert!(ctrl.handle_key(key_mod(KeyCode::Char('{'), altgr)));
    assert_eq!(ctrl.buffers.save_as.draft, "{");
    ctrl.handle_key(key(KeyCode::Esc));

    ctrl.handle_key(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(ctrl.handle_key(key_mod(KeyCode::Char('@'), altgr)));
    assert_eq!(ctrl.tree.quick_open.query, "@");
    ctrl.handle_key(key(KeyCode::Esc));
}

#[test]
fn crlf_file_normalizes_for_editing_and_preserves_crlf_on_save() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("win.txt"), "first\r\nsecond\r\n").unwrap();

    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("win.txt")).unwrap();
    assert!(ctrl.is_editing());
    assert!(!ctrl.buffers.is_dirty("win.txt"));
    assert!(
        !ctrl
            .buffers
            .active_buffer()
            .unwrap()
            .content()
            .contains('\r'),
        "in-memory editor content must never contain raw CR"
    );

    // Home/End work cleanly without splitting CRLF; rendered cells contain no CR.
    ctrl.handle_key(key(KeyCode::End));
    type_str(&mut ctrl, "!");
    let (frame, _) = render_to_string(&ctrl, 80, 24, WorkspaceRenderOptions::new(&DARK_PALETTE));
    assert!(!frame.contains('\r'));
    assert!(frame.contains("first!"));

    // Atomic save preserves CRLF on disk.
    ctrl.handle_key(key_mod(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(!ctrl.buffers.is_dirty("win.txt"));
    assert_eq!(
        fs::read_to_string(dir.path().join("win.txt")).unwrap(),
        "first!\r\nsecond\r\n"
    );
}

#[test]
fn cursor_movement_preserves_status_and_viewer_scroll_clamps_at_eof() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("notes.txt")).unwrap();

    // Dirty buffer + visible status error/notice: pure cursor moves MUST NOT erase it.
    type_str(&mut ctrl, "X");
    ctrl.set_status("disk warning", EditorStatusTone::Warning);
    ctrl.handle_key(key(KeyCode::Right));
    ctrl.handle_key(key(KeyCode::Down));
    ctrl.handle_key(key(KeyCode::Home));
    ctrl.handle_key(key(KeyCode::End));
    assert_eq!(ctrl.status_text(), "disk warning");
    assert_eq!(ctrl.status_tone(), EditorStatusTone::Warning);

    // An actual content mutation clears the stale status note.
    type_str(&mut ctrl, "Y");
    assert_eq!(ctrl.status_text(), "");

    // Read-only viewer scroll clamps cleanly at EOF (never grows unbounded).
    assert!(ctrl.open_path("workspace/cards/mira.md"));
    assert_eq!(ctrl.view_mode(), ViewMode::Preview);
    for _ in 0..50 {
        ctrl.handle_key(key(KeyCode::PageDown));
        ctrl.handle_key(key(KeyCode::Down));
    }
    let line_count = ctrl
        .open_file()
        .and_then(WorkspaceFilePreview::lines)
        .unwrap()
        .len();
    assert!(
        ctrl.viewer_scroll() < line_count,
        "viewer_scroll {} must clamp within line_count {line_count}",
        ctrl.viewer_scroll()
    );
}

#[test]
fn dirty_confirm_chains_overwrite_close_and_save_as_rejects_existing_directory() {
    let dir = setup_project();
    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("notes.txt")).unwrap();
    type_str(&mut ctrl, "EDITED ");

    // Save As onto an existing directory must fail immediately (never SaveAsOverwrite).
    ctrl.handle_key(key_mod(
        KeyCode::Char('S'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    type_str(&mut ctrl, "novels");
    ctrl.handle_key(key(KeyCode::Enter));
    assert!(ctrl.dialog().is_none());
    assert_eq!(ctrl.status_tone(), EditorStatusTone::Error);
    assert!(ctrl.status_text().contains("directory"));

    // DirtyConfirm 'y' hitting an external conflict chains through OverwriteConfirm 'o' to close!
    let tmp = dir.path().join("notes.ext");
    fs::write(&tmp, "EXT CHANGE\n").unwrap();
    fs::rename(&tmp, dir.path().join("notes.txt")).unwrap();

    ctrl.handle_key(key(KeyCode::Esc));
    assert!(matches!(
        ctrl.dialog(),
        Some(WorkspaceDialog::DirtyConfirm { .. })
    ));
    ctrl.handle_key(key(KeyCode::Char('y')));
    assert!(matches!(
        ctrl.dialog(),
        Some(WorkspaceDialog::OverwriteConfirm { .. })
    ));
    assert!(
        ctrl.open_file().is_some(),
        "must not close before overwrite"
    );
    ctrl.handle_key(key(KeyCode::Char('o')));
    assert!(ctrl.dialog().is_none());
    assert!(ctrl.open_file().is_none(), "close_after_save must complete");
    assert_eq!(ctrl.focus_region(), WorkspaceFocusRegion::Tree);
    assert!(
        fs::read_to_string(dir.path().join("notes.txt"))
            .unwrap()
            .starts_with("EDITED ")
    );
}

#[test]
fn image_metadata_handles_valid_and_malformed_headers_without_panicking() {
    // Valid JPEG with SOF0 (width=320, height=240).
    let jpeg = vec![
        0xff, 0xd8, // SOI
        0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, // APP0 dummy
        0xff, 0xc0, 0x00, 0x0b, 0x08, // SOF0, len=11, precision=8
        0x00, 0xf0, // height = 240
        0x01, 0x40, // width = 320
        0x03, 0x01, 0x11, 0x00,
    ];
    assert_eq!(
        parse_image_metadata(&jpeg, "photo.jpg"),
        (
            ImageFormat::Jpeg,
            Some(ImageDimensions {
                width: 320,
                height: 240
            })
        )
    );

    // Valid WebP VP8X (100x50 -> stored as width-1=99, height-1=49 in 24-bit LE).
    let mut webp_vp8x = Vec::new();
    webp_vp8x.extend_from_slice(b"RIFF\x24\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x00\x00\x00\x00");
    webp_vp8x.extend_from_slice(&[99, 0, 0, 49, 0, 0]);
    assert_eq!(
        parse_image_metadata(&webp_vp8x, "x.webp"),
        (
            ImageFormat::Webp,
            Some(ImageDimensions {
                width: 100,
                height: 50
            })
        )
    );

    // Valid BMP (top-down negative height = -20, width = 40).
    let mut bmp = vec![0u8; 26];
    bmp[0] = b'B';
    bmp[1] = b'M';
    bmp[18..22].copy_from_slice(&40i32.to_le_bytes());
    bmp[22..26].copy_from_slice(&(-20i32).to_le_bytes());
    assert_eq!(
        parse_image_metadata(&bmp, "pic.bmp"),
        (
            ImageFormat::Bmp,
            Some(ImageDimensions {
                width: 40,
                height: 20
            })
        )
    );

    // Malformed / truncated headers & BMP i32::MIN & JPEG seg_len=0/OOB must never panic.
    let mut bmp_min = vec![0u8; 26];
    bmp_min[0] = b'B';
    bmp_min[1] = b'M';
    bmp_min[18..22].copy_from_slice(&10i32.to_le_bytes());
    bmp_min[22..26].copy_from_slice(&i32::MIN.to_le_bytes());
    let (fmt, dims) = parse_image_metadata(&bmp_min, "min.bmp");
    assert_eq!(fmt, ImageFormat::Bmp);
    assert_eq!(
        dims,
        Some(ImageDimensions {
            width: 10,
            height: 1u32 << 31
        })
    );

    for (bytes, name) in [
        (&b"\x89PNG\r\n\x1a\n\x00"[..], "short.png"),
        (&b"GIF89a\x01"[..], "short.gif"),
        (&b"RIFF\x00\x00\x00\x00WEBPVP8L\x00"[..], "short.webp"),
        (&[0xff, 0xd8, 0xff, 0xc0, 0x00, 0x00][..], "zero_len.jpg"),
        (&[0xff, 0xd8, 0xff, 0xc0, 0xff, 0xff, 0x08][..], "oob.jpg"),
        (&b"BM\x00\x00"[..], "short.bmp"),
    ] {
        let _ = parse_image_metadata(bytes, name);
    }
}

#[test]
fn unicode_case_folding_find_matches_keep_exact_utf8_boundaries_and_render_selection() {
    let dir = TempDir::new().unwrap();
    let text = "İ alpha ß ALPHA 中文\n";
    fs::write(dir.path().join("i18n.txt"), text).unwrap();

    // Preceding `İ` expands in byte length under `.to_lowercase()`, yet offsets stay exact.
    let matches = compute_find_matches(text, "alpha");
    assert_eq!(matches.len(), 2);
    assert_eq!(&text[matches[0].0..matches[0].1], "alpha");
    assert_eq!(&text[matches[1].0..matches[1].1], "ALPHA");

    let eszett = compute_find_matches(text, "ß");
    assert_eq!(eszett.len(), 1);
    assert_eq!(&text[eszett[0].0..eszett[0].1], "ß");

    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("i18n.txt")).unwrap();
    ctrl.handle_key(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
    type_str(&mut ctrl, "alpha");
    assert_eq!(ctrl.buffers.find.matches.len(), 2);
    let (frame, _) = render_to_string(&ctrl, 80, 24, WorkspaceRenderOptions::new(&DARK_PALETTE));
    assert!(frame.contains("find:"));
    assert!(frame.contains("1/2"));
    assert!(frame.contains("ALPHA"));
}

#[test]
fn save_as_records_real_stamp_preventing_false_overwrite_conflict() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("orig.txt"), "hello\n").unwrap();

    let mut ctrl = WorkspaceController::new(dir.path());
    ctrl.open_workspace_target(Some("orig.txt")).unwrap();
    type_str(&mut ctrl, "world ");

    ctrl.handle_key(key_mod(
        KeyCode::Char('S'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    type_str(&mut ctrl, "sub/copied.txt");
    ctrl.handle_key(key(KeyCode::Enter));
    assert_eq!(ctrl.buffers.active_path(), Some("sub/copied.txt"));
    assert!(!ctrl.buffers.is_dirty("sub/copied.txt"));

    // Subsequent Ctrl+S must succeed immediately without a spurious overwrite confirm.
    type_str(&mut ctrl, "again ");
    ctrl.handle_key(key_mod(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(ctrl.dialog().is_none());
    assert!(!ctrl.buffers.is_dirty("sub/copied.txt"));
    assert_eq!(
        fs::read_to_string(Path::new(dir.path()).join("sub/copied.txt")).unwrap(),
        "again world hello\n"
    );
}
