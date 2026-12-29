use super::{Action, Rows};
use std::collections::{BTreeSet, HashMap};

/// One row has keyboard focus and drives Details. Additional selections are
/// tracked in the full list, even when a native widget only holds one page.
#[derive(Default)]
pub struct TransferSelection {
    items: BTreeSet<usize>,
    anchor: Option<usize>,
}

impl TransferSelection {
    #[cfg(target_os = "macos")]
    pub fn native(items: Vec<usize>) -> Self {
        Self { items: items.into_iter().collect(), anchor: None }
    }
    pub fn contains(&self, at: usize) -> bool {
        self.items.contains(&at)
    }
    pub fn indices(&self) -> Vec<usize> {
        self.items.iter().copied().collect()
    }

    pub fn click(&mut self, focus: Option<usize>, at: usize, toggle: bool, shift: bool) -> Option<usize> {
        if !self.items.contains(&focus.unwrap_or(usize::MAX)) {
            self.items.clear();
            self.items.extend(focus);
            self.anchor = focus;
        }
        if shift {
            let start = *self.anchor.get_or_insert(focus.unwrap_or(at));
            if !toggle {
                self.items.clear()
            }
            self.items.extend(start.min(at)..=start.max(at));
        } else {
            if !toggle {
                self.items.clear()
            }
            self.anchor = Some(at);
            if !self.items.insert(at) {
                self.items.remove(&at);
                return focus.filter(|i| self.contains(*i)).or_else(|| self.items.last().copied());
            }
        }
        Some(at)
    }

    pub fn restore(&mut self, old: &Rows, new: &Rows, focus: Option<usize>, keep: bool) -> Option<usize> {
        if !keep || self.items.len() < 2 {
            *self = Self::default();
            return focus;
        }
        let mut selected = HashMap::new();
        for &i in &self.items {
            if let Some(key) = old.transfer_key(i) {
                selected.insert(key, self.anchor == Some(i));
            }
        }
        self.items.clear();
        self.anchor = None;
        for i in 0..new.len() {
            if let Some(anchor) = new.transfer_key(i).and_then(|k| selected.remove(&k)) {
                if anchor {
                    self.anchor = Some(i)
                }
                self.items.insert(i);
                if selected.is_empty() {
                    break;
                }
            }
        }
        focus.filter(|&i| self.contains(i)).or_else(|| self.items.first().copied()).or(focus)
    }

    /// Mixed selections may contain both paused and running jobs. Only offer
    /// actions that apply to at least one of the selected transfers.
    pub fn menu(&self, rows: &Rows, at: usize, single: &[Action]) -> Vec<Action> {
        use Action::*;
        if self.items.len() < 2 || !self.contains(at) {
            return single.to_vec();
        }
        let mut options = vec![];
        for action in
            [Pause, Resume, Priority(super::Priority::Normal), SetLocation, Cancel, CancelMove, DeleteTransfer]
        {
            let available = self.items.iter().any(|&i| {
                let Some(row) = rows.get(i) else {
                    return matches!(action, SetLocation | DeleteTransfer) && rows.transfer_key(i).is_some();
                };
                row.actions.iter().any(|a| *a == action || matches!((a, action), (Priority(_), Priority(_))))
            });
            if available {
                options.push(action)
            }
        }
        options
    }
}

#[test]
fn transfer_selection_toggles_extends_and_tracks_rows_across_sorts() {
    let rows = |ids: &[i64]| {
        Rows::from(
            ids.iter()
                .map(|&id| super::Row {
                    history_id: Some(id),
                    actions: vec![Action::SetLocation, Action::DeleteTransfer],
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )
    };
    let mut sel = TransferSelection::default();
    let old = rows(&[4, 3, 2, 1]);
    assert_eq!(sel.click(Some(0), 2, true, false), Some(2));
    assert_eq!(sel.indices(), [0, 2]);
    assert_eq!(sel.click(Some(2), 0, true, false), Some(2));
    assert_eq!(sel.indices(), [2]);
    sel.click(Some(2), 3, false, false);
    sel.click(Some(3), 1, false, true);
    assert_eq!(sel.indices(), [1, 2, 3]);
    assert_eq!(sel.menu(&old, 3, &[]), [Action::SetLocation, Action::DeleteTransfer]);
    let mut moving = rows(&[1, 2, 3, 4]);
    moving[3].actions = vec![Action::Reveal, Action::CancelMove];
    assert_eq!(sel.menu(&moving, 3, &[]), [Action::SetLocation, Action::CancelMove, Action::DeleteTransfer]);
    let new = rows(&[1, 4, 3, 5]);
    sel.restore(&old, &new, Some(2), true);
    assert_eq!(sel.indices(), [0, 2]);
    sel.click(Some(2), 1, false, true);
    assert_eq!(sel.indices(), [0, 1]);
    sel.restore(&new, &new, None, false);
    assert!(sel.indices().is_empty());
}
