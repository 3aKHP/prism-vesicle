//! Shared read-only reading controller for all 13 non-composer `BottomSurface`
//! modes. Preserves per-kind anchor state across temporary cover, resets on
//! new `(identity, key)`, refuses activation when busy/obscured, and preserves
//! logical anchors across terminal width changes.

use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::{
    panels::{BottomSurfaceKind, PromptZone},
    theme::ThemePalette,
};

use super::document::{
    ReadingAnchor, ReadingDocument, ReadingRow, build_reading_rows, reading_anchor_index,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct KindReadingState {
    identity: String,
    key: String,
    active: bool,
    expanded: bool,
    anchor: ReadingAnchor,
}

#[derive(Clone, Debug, Default)]
pub struct ReadingController {
    states: HashMap<BottomSurfaceKind, KindReadingState>,
    current_document: Option<ReadingDocument>,
    rows: Vec<ReadingRow>,
    width: u16,
    height: u16,
    obscured: bool,
}

impl ReadingController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_obscured(&mut self, obscured: bool) {
        self.obscured = obscured;
    }

    pub fn is_obscured(&self) -> bool {
        self.obscured
    }

    /// Synchronize the controller with the active surface's projected document
    /// and the full set of currently mounted `live_kinds`.
    ///
    /// Closed kinds are pruned; temporarily covered live owners retain their
    /// reading state and anchor; new `(identity, key)` pairs reset state.
    pub fn sync(
        &mut self,
        document: Option<ReadingDocument>,
        live_kinds: &[BottomSurfaceKind],
        width: u16,
        height: u16,
        palette: &ThemePalette,
    ) {
        let live: HashSet<BottomSurfaceKind> = live_kinds.iter().copied().collect();
        self.states.retain(|kind, _| live.contains(kind));

        self.width = width;
        self.height = height;

        if let Some(doc) = document {
            match self.states.get_mut(&doc.kind) {
                Some(prev) if prev.identity == doc.identity && prev.key == doc.key => {
                    if prev.active && doc.hidden {
                        prev.expanded = true;
                    }
                }
                _ => {
                    self.states.insert(
                        doc.kind,
                        KindReadingState {
                            identity: doc.identity.clone(),
                            key: doc.key.clone(),
                            active: false,
                            expanded: false,
                            anchor: ReadingAnchor::default(),
                        },
                    );
                }
            }
            self.rows = build_reading_rows(&doc, content_width(width), palette);
            self.current_document = Some(doc);
        } else {
            self.current_document = None;
            self.rows.clear();
        }
    }

    /// Recompute wrapped rows for a new terminal size while keeping the
    /// logical `(block, node, line, offset, gap)` anchor untouched.
    pub fn relayout(&mut self, new_width: u16, new_height: u16, palette: &ThemePalette) {
        self.width = new_width;
        self.height = new_height;
        if let Some(doc) = &self.current_document {
            self.rows = build_reading_rows(doc, content_width(new_width), palette);
        }
    }

    pub fn is_available(&self) -> bool {
        !self.obscured
            && self
                .current_document
                .as_ref()
                .is_some_and(|doc| doc.enabled)
    }

    pub fn is_active(&self) -> bool {
        self.is_available() && self.current_state().is_some_and(|state| state.active)
    }

    pub fn is_expanded(&self) -> bool {
        self.is_active() && self.current_state().is_some_and(|state| state.expanded)
    }

    pub fn prompt_zone(&self) -> PromptZone {
        if self.is_active() && !self.is_expanded() {
            PromptZone::Body
        } else {
            PromptZone::Options
        }
    }

    pub fn document(&self) -> Option<&ReadingDocument> {
        self.current_document.as_ref()
    }

    pub fn rows(&self) -> &[ReadingRow] {
        &self.rows
    }

    pub fn anchor(&self) -> Option<&ReadingAnchor> {
        self.current_state().map(|state| &state.anchor)
    }

    pub fn tracked_kind_count(&self) -> usize {
        self.states.len()
    }

    pub fn capacity(&self) -> usize {
        usize::from(self.height).saturating_sub(3).max(1)
    }

    pub fn max_offset(&self) -> usize {
        self.rows.len().saturating_sub(self.capacity())
    }

    pub fn start(&self) -> usize {
        let default_anchor = ReadingAnchor::default();
        let anchor = self.anchor().unwrap_or(&default_anchor);
        reading_anchor_index(&self.rows, anchor).min(self.max_offset())
    }

    pub fn end(&self) -> usize {
        (self.start() + self.capacity()).min(self.rows.len())
    }

    pub fn scroll_to(&mut self, index: usize) {
        if self.rows.is_empty() {
            return;
        }
        let target = index.min(self.max_offset());
        let next_anchor = self.rows[target].anchor.clone();
        if let Some(state) = self.current_state_mut() {
            state.anchor = next_anchor;
        }
    }

    /// Apply a mouse-wheel scroll delta (positive = down, negative = up) and
    /// immediately update the shared reading anchor so frame sync never snaps
    /// back to a stale position.
    pub fn scroll_wheel(&mut self, delta: i32) -> bool {
        if !self.is_active() {
            return false;
        }
        let current = self.start() as isize;
        let max = self.max_offset() as isize;
        let next = (current + delta as isize).clamp(0, max) as usize;
        self.scroll_to(next);
        true
    }

    /// Handle a keyboard event for the shared reading surface.
    ///
    /// - Ignores Windows `KeyEventKind::Release`.
    /// - Refuses to activate when obscured or `!document.enabled` (busy).
    /// - `Tab`/`Shift+Tab` enters reading (expanding when `document.hidden`).
    /// - While active: `Tab`/`Shift+Tab`/`Enter`/`Esc` ONLY exit reading
    ///   without submitting, rejecting, or clearing panel input; navigation
    ///   keys update the anchor; all other keys are swallowed to protect the
    ///   underlying panel.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if matches!(key.kind, KeyEventKind::Release) {
            return false;
        }
        let Some(doc) = self.current_document.as_ref() else {
            return false;
        };
        if self.obscured || !doc.enabled {
            return false;
        }
        let hidden = doc.hidden;
        let is_tab = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Tab | KeyCode::BackTab);

        let Some(active) = self.current_state().map(|s| s.active) else {
            return false;
        };

        if !active {
            if !is_tab {
                return false;
            }
            if let Some(state) = self.current_state_mut() {
                state.active = true;
                state.expanded = hidden;
            }
            return true;
        }

        if is_tab || matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
            if let Some(state) = self.current_state_mut() {
                state.active = false;
                state.expanded = false;
            }
            return true;
        }

        let is_ctrl_p = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('p' | 'P'));
        let is_ctrl_n = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('n' | 'N'));

        if matches!(key.code, KeyCode::Up) || is_ctrl_p {
            self.scroll_to(self.start().saturating_sub(1));
        } else if matches!(key.code, KeyCode::Down) || is_ctrl_n {
            self.scroll_to(self.start().saturating_add(1));
        } else if matches!(key.code, KeyCode::PageUp) {
            self.scroll_to(self.start().saturating_sub(self.capacity()));
        } else if matches!(key.code, KeyCode::PageDown) {
            self.scroll_to(self.start().saturating_add(self.capacity()));
        } else if matches!(key.code, KeyCode::Home) {
            self.scroll_to(0);
        } else if matches!(key.code, KeyCode::End) {
            self.scroll_to(self.rows.len());
        }
        // Swallow all other keys while reading is active so underlying panel
        // editors/buttons remain strictly inaccessible.
        true
    }

    fn current_state(&self) -> Option<&KindReadingState> {
        let doc = self.current_document.as_ref()?;
        let state = self.states.get(&doc.kind)?;
        (state.identity == doc.identity && state.key == doc.key).then_some(state)
    }

    fn current_state_mut(&mut self) -> Option<&mut KindReadingState> {
        let doc = self.current_document.as_ref()?;
        let kind = doc.kind;
        let identity = doc.identity.as_str();
        let key = doc.key.as_str();
        let state = self.states.get_mut(&kind)?;
        (state.identity == identity && state.key == key).then_some(state)
    }
}

fn content_width(width: u16) -> usize {
    usize::from(width).saturating_sub(4).max(1)
}
