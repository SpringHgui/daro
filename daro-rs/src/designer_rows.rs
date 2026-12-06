use super::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum DesignRowGrid {
    Fields,
    Indexes,
    ForeignKeys,
    Uniques,
    Checks,
    Excludes,
    Rules,
    Triggers,
    Parameters,
    Preview,
}

use DesignRowGrid::*;

impl DesignRowGrid {
    fn active(tab: &OpenTab, ds: &DesignerState, postgres: bool) -> Option<Self> {
        if ds.loading || ds.saving || ds.popup.is_some() {
            return None;
        }
        match (tab.cat, ds.sub) {
            (0, 0) => Some(Fields),
            (0, 1) => Some(Indexes),
            (0, 2) => Some(ForeignKeys),
            (0, 3) => Some(Uniques),
            (0, 4) => Some(Checks),
            (0, 5) if postgres => Some(Excludes),
            (0, 6) if postgres => Some(Rules),
            (0, 7) => Some(Triggers),
            (1, 1) if postgres => Some(Rules),
            (3, 0) => Some(Parameters),
            _ => None,
        }
    }

    fn current(self, ds: &mut DesignerState) -> Option<&mut usize> {
        Some(match self {
            Fields => &mut ds.sel,
            Indexes => &mut ds.index_sel,
            ForeignKeys => &mut ds.fk_sel,
            Uniques => &mut ds.unique_sel,
            Checks => &mut ds.check_sel,
            Excludes => &mut ds.exclude_sel,
            Rules => &mut ds.rule_sel,
            Triggers => &mut ds.trig_sel,
            Parameters => &mut ds.param_sel,
            Preview => &mut ds.preview.as_mut()?.outcome.cell.0,
        })
    }
}

#[derive(Clone)]
pub(super) struct DesignRowSelection {
    grid: DesignRowGrid,
    anchor: usize,
    rows: BTreeSet<usize>,
    dragging: bool,
}

impl DesignerState {
    pub(super) fn row_selected(&self, grid: DesignRowGrid, row: usize) -> bool {
        self.row_selection
            .as_ref()
            .is_some_and(|sel| sel.grid == grid && sel.rows.contains(&row))
    }

    pub(super) fn row_cursor_visible(&self, grid: DesignRowGrid, row: usize) -> bool {
        self.row_selection
            .as_ref()
            .is_none_or(|sel| sel.grid != grid || sel.rows.contains(&row))
    }
}

#[derive(Serialize, Deserialize)]
struct DesignRowsClipboard {
    daro_design_grid: DesignRowGrid,
    rows: serde_json::Value,
}

// A default trailing row is the designer's placeholder. Keep any partially
// configured row and leave the target's saved baseline intact.
fn append_rows<T: Default + PartialEq, E: Default>(
    target: &mut Vec<T>,
    edits: &mut Vec<E>,
    rows: Vec<T>,
) -> usize {
    if target.last().is_some_and(|last| *last == T::default()) {
        target.pop();
        edits.truncate(target.len());
    }
    let start = target.len();
    target.extend(rows);
    start
}

impl DaroApp {
    pub(super) fn design_row_gutter(
        cx: &Context<Self>,
        did: u64,
        grid: DesignRowGrid,
        row: usize,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
            window.blur(cx);
            gpui_kit::base::TextSelection::clear(window, cx);
            this.design_row_press(did, grid, row, ev.modifiers, cx);
        })
    }

    pub(super) fn design_row_motion(
        cx: &Context<Self>,
        did: u64,
        grid: DesignRowGrid,
        row: usize,
    ) -> impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
            if ev.dragging() {
                this.design_row_hover(did, grid, row, cx);
            }
        })
    }

    fn design_row_press(
        &mut self,
        did: u64,
        grid: DesignRowGrid,
        row: usize,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let Some(ds) = self
            .opened
            .iter_mut()
            .find(|t| t.did == did)
            .and_then(|t| t.dstate.as_mut())
        else {
            return;
        };
        let Some(current) = grid.current(ds) else {
            return;
        };
        let previous = std::mem::replace(current, row);
        let old = ds.row_selection.take().filter(|sel| sel.grid == grid);
        let toggle = modifiers.control || modifiers.platform;
        let (anchor, rows) = if modifiers.shift {
            let anchor = old.as_ref().map_or(previous, |sel| sel.anchor);
            (anchor, (anchor.min(row)..=anchor.max(row)).collect())
        } else if toggle {
            let mut rows = old.map_or_else(BTreeSet::new, |sel| sel.rows);
            if !rows.remove(&row) {
                rows.insert(row);
            }
            (row, rows)
        } else {
            (row, BTreeSet::from([row]))
        };
        ds.row_selection = Some(DesignRowSelection {
            grid,
            anchor,
            rows,
            dragging: !toggle,
        });
        cx.notify();
    }

    fn design_row_hover(
        &mut self,
        did: u64,
        grid: DesignRowGrid,
        row: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(ds) = self
            .opened
            .iter_mut()
            .find(|t| t.did == did)
            .and_then(|t| t.dstate.as_mut())
        else {
            return;
        };
        let Some(sel) = ds.row_selection.as_mut() else {
            return;
        };
        if sel.grid != grid || !sel.dragging {
            return;
        }
        let rows = (sel.anchor.min(row)..=sel.anchor.max(row)).collect();
        if sel.rows != rows {
            sel.rows = rows;
            if let Some(current) = grid.current(ds) {
                *current = row;
            }
            cx.notify();
        }
    }

    pub(super) fn design_row_drag_end(&mut self) {
        if let Some(sel) = self
            .active_tab
            .checked_sub(1)
            .and_then(|ix| self.opened.get_mut(ix))
            .and_then(|t| t.dstate.as_mut())
            .and_then(|ds| ds.row_selection.as_mut())
        {
            sel.dragging = false;
        }
    }

    pub(super) fn design_copy_rows(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(tab) = self
            .active_tab
            .checked_sub(1)
            .and_then(|ix| self.opened.get(ix))
        else {
            return false;
        };
        let Some(ds) = tab.dstate.as_ref() else {
            return false;
        };
        let Some(sel) = ds.row_selection.as_ref() else {
            return false;
        };
        if sel.rows.is_empty() {
            return false;
        }
        if sel.grid == Preview {
            let Some(pv) = ds.preview.as_ref().filter(|pv| pv.pane == 1) else {
                return false;
            };
            let Some(rows) = pv.outcome.result.as_ref() else {
                return false;
            };
            let text = sel
                .rows
                .iter()
                .filter_map(|&row| rows.get(row))
                .map(|row| row.join("\t"))
                .collect::<Vec<_>>()
                .join("\n");
            self.grid_clip = Some(GridClip {
                text: text.clone(),
                cols: pv
                    .outcome
                    .columns
                    .iter()
                    .map(|col| col.name.clone())
                    .collect(),
            });
            self.table_clip = None;
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            return true;
        }
        let postgres = self
            .conns
            .iter()
            .any(|c| c.name == tab.conn_name && c.kind == mock::DbKind::PostgreSql);
        if DesignRowGrid::active(tab, ds, postgres) != Some(sel.grid) {
            return false;
        }
        fn encode<T: Serialize>(rows: &[T], selection: &BTreeSet<usize>) -> serde_json::Value {
            let rows: Vec<_> = selection.iter().filter_map(|&row| rows.get(row)).collect();
            serde_json::to_value(rows).expect("design rows contain serializable data")
        }
        let rows = match sel.grid {
            Fields => encode(&ds.cols, &sel.rows),
            Indexes => encode(&ds.indexes, &sel.rows),
            ForeignKeys => encode(&ds.fks, &sel.rows),
            Uniques => encode(&ds.uniques, &sel.rows),
            Checks => encode(&ds.checks, &sel.rows),
            Excludes => encode(&ds.excludes, &sel.rows),
            Rules => encode(&ds.rules, &sel.rows),
            Triggers => encode(&ds.triggers, &sel.rows),
            Parameters => encode(&ds.params, &sel.rows),
            Preview => unreachable!(),
        };
        self.table_clip = None;
        self.grid_clip = None;
        let text = serde_json::to_string_pretty(&DesignRowsClipboard {
            daro_design_grid: sel.grid,
            rows,
        })
        .expect("design rows contain serializable data");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        true
    }

    pub(super) fn design_paste_rows(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self
            .active_tab
            .checked_sub(1)
            .and_then(|ix| self.opened.get_mut(ix))
        else {
            return false;
        };
        let Some(ds) = tab.dstate.as_ref() else {
            return false;
        };
        let postgres = self
            .conns
            .iter()
            .any(|c| c.name == tab.conn_name && c.kind == mock::DbKind::PostgreSql);
        let Some(grid) = DesignRowGrid::active(tab, ds, postgres) else {
            return false;
        };
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return false;
        };
        let Ok(clip) = serde_json::from_str::<DesignRowsClipboard>(&text) else {
            return false;
        };
        if clip.daro_design_grid != grid {
            return false;
        }
        let Some(ds) = tab.dstate.as_mut() else {
            return false;
        };
        fn paste<T: DeserializeOwned + Default + PartialEq, E: Default>(
            target: &mut Vec<T>,
            edits: &mut Vec<E>,
            value: serde_json::Value,
        ) -> Option<std::ops::Range<usize>> {
            let rows: Vec<T> = serde_json::from_value(value).ok()?;
            if rows.is_empty() {
                return None;
            }
            let start = append_rows(target, edits, rows);
            Some(start..target.len())
        }
        let pasted = match grid {
            Fields => paste(&mut ds.cols, &mut ds.edits, clip.rows),
            Indexes => paste(&mut ds.indexes, &mut ds.index_edits, clip.rows),
            ForeignKeys => paste(&mut ds.fks, &mut ds.fk_edits, clip.rows),
            Uniques => paste(&mut ds.uniques, &mut ds.unique_edits, clip.rows),
            Checks => paste(&mut ds.checks, &mut ds.check_edits, clip.rows),
            Excludes => paste(&mut ds.excludes, &mut ds.exclude_edits, clip.rows),
            Rules => paste(&mut ds.rules, &mut ds.rule_edits, clip.rows),
            Triggers => paste(&mut ds.triggers, &mut ds.trigger_edits, clip.rows),
            Parameters => paste(&mut ds.params, &mut ds.param_edits, clip.rows),
            Preview => unreachable!(),
        };
        let Some(pasted) = pasted else { return false };
        let first = pasted.start;
        if let Some(current) = grid.current(ds) {
            *current = first;
        }
        ds.row_selection = Some(DesignRowSelection {
            grid,
            anchor: first,
            rows: pasted.collect(),
            dragging: false,
        });
        ds.note = None;
        let did = tab.did;
        match grid {
            Fields => self.spawn_design_editors(did, window, cx),
            Indexes => self.spawn_index_editors(did, window, cx),
            ForeignKeys => self.spawn_fk_editors(did, window, cx),
            Uniques => self.spawn_unique_editors(did, window, cx),
            Checks => self.spawn_check_editors(did, window, cx),
            Excludes => self.spawn_exclude_editors(did, window, cx),
            Rules => self.spawn_rule_editors(did, window, cx),
            Triggers => self.spawn_trigger_editors(did, window, cx),
            Parameters => self.spawn_param_editors(did, window, cx),
            Preview => unreachable!(),
        }
        cx.notify();
        true
    }
}
