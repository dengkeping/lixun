//! Source selection and two-step synchronization in the dashboard.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use lixun_ipc::{SourceStatus, SourceSyncState};
use ratatui::widgets::TableState;

#[derive(Default)]
pub struct Sources {
    open: bool,
    pending: Option<String>,
    pub(super) rows: Vec<SourceStatus>,
    pub(super) table: TableState,
    pub(super) confirming: bool,
    pub(super) message: Option<String>,
    pub(super) detail_scroll: usize,
    pub(super) max_scroll: usize,
}

impl Sources {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn take_pending(&mut self) -> Option<String> {
        self.pending.take()
    }

    pub fn sync_result(&mut self, result: Result<(), String>) {
        self.message = result
            .err()
            .map(|error| format!("Sync request failed: {error}"));
    }

    pub fn update(&mut self, result: Result<Vec<SourceStatus>, String>) {
        let rows = match result {
            Ok(rows) => rows,
            Err(error) => {
                self.close_selection();
                self.message = Some(format!("Sources unavailable: {error}"));
                return;
            }
        };
        // A poll may reorder, remove or replace instances while a prompt
        // is visible. Keep confirmation bound to the same daemon identity.
        let same = self.selected().and_then(|selected| {
            rows.iter()
                .position(|row| row.instance_id == selected.instance_id)
        });
        if same.is_none() {
            self.confirming = false;
            self.detail_scroll = 0;
            self.message = None;
        }
        self.rows = rows;
        self.table
            .select(same.or_else(|| (!self.rows.is_empty()).then_some(0)));
        if !self.can_sync() {
            self.confirming = false;
        }
    }

    fn close_selection(&mut self) {
        self.rows.clear();
        self.table.select(None);
        self.confirming = false;
        self.detail_scroll = 0;
    }

    pub(super) fn selected(&self) -> Option<&SourceStatus> {
        self.table.selected().and_then(|i| self.rows.get(i))
    }

    pub(super) fn can_sync(&self) -> bool {
        self.pending.is_none()
            && self.selected().is_some_and(|s| {
                !matches!(s.manual, SourceSyncState::Queued | SourceSyncState::Running)
            })
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.code == KeyCode::F(2) {
            if key.kind == KeyEventKind::Press {
                self.open = !self.open;
                self.close_selection();
                self.message = self.open.then(|| "Loading sources…".into());
            }
            return;
        }
        if self.confirming && !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            match key.code {
                KeyCode::Char('y' | 'Y')
                    if self.can_sync()
                        && key.kind == KeyEventKind::Press
                        && KeyModifiers::SHIFT.contains(key.modifiers) =>
                {
                    self.pending = self.selected().map(|s| s.instance_id.clone());
                    self.confirming = false;
                    self.message = Some("Requesting sync…".into());
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc | KeyCode::Enter => self.confirming = false,
                _ => {}
            }
            return;
        }
        let last = self.rows.len().saturating_sub(1);
        let current = self.table.selected().unwrap_or_default();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.open = false,
            KeyCode::Up | KeyCode::Char('k') => self.select(current.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.select((current + 1).min(last)),
            KeyCode::Home => self.select(0),
            KeyCode::End => self.select(last),
            KeyCode::PageUp => self.detail_scroll = self.detail_scroll.saturating_sub(1),
            KeyCode::PageDown => self.detail_scroll = (self.detail_scroll + 1).min(self.max_scroll),
            KeyCode::Enter if self.can_sync() => {
                self.confirming = true;
                self.message = None;
                self.detail_scroll = 0;
            }
            _ => {}
        }
    }

    fn select(&mut self, row: usize) {
        if row < self.rows.len() && self.pending.is_none() {
            self.table.select(Some(row));
            self.detail_scroll = 0;
            self.message = None;
        }
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) {
        if !self.confirming
            && let Some(i) = self.table.selected()
        {
            match mouse.kind {
                MouseEventKind::ScrollUp => self.select(i.saturating_sub(1)),
                MouseEventKind::ScrollDown => self.select(i + 1),
                _ => {}
            }
        }
    }
}
