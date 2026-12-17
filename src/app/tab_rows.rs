//! The strip's rows as the window sees them. Each row's element keeps its own
//! animation, so rows that come and go are inserted and removed where they are
//! instead of trading contents with their neighbours.

use std::collections::HashSet;

use slint::{Model, VecModel};

use super::strip::TabId;
use crate::ui::TabRow;

fn key(row: &TabRow) -> (i32, i32) {
    (row.kind, row.id)
}

/// `rows`, plus those on screen for tabs in `leaving`, each behind the
/// neighbour it had.
pub fn keep_leaving(shown: &VecModel<TabRow>, mut rows: Vec<TabRow>, leaving: &HashSet<TabId>) -> Vec<TabRow> {
    let mut after = None;
    for mut old in shown.iter() {
        if old.kind == 0 && leaving.contains(&old.id) && !rows.iter().any(|r| key(r) == key(&old)) {
            let at = after.and_then(|a| rows.iter().position(|r| key(r) == a)).map_or(0, |i| i + 1);
            (old.closing, old.fresh) = (true, false);
            after = Some(key(&old));
            rows.insert(at, old);
        } else if rows.iter().any(|r| key(r) == key(&old)) {
            after = Some(key(&old));
        }
    }
    rows
}

/// Bring `model` to `rows`. Rows that only changed places trade contents, as a
/// finished drag expects.
pub fn update(model: &VecModel<TabRow>, rows: Vec<TabRow>) {
    let wanted: HashSet<_> = rows.iter().map(key).collect();
    for at in (0..model.row_count()).rev() {
        if model.row_data(at).is_some_and(|r| !wanted.contains(&key(&r))) {
            model.remove(at);
        }
    }
    let had: HashSet<_> = model.iter().map(|r| key(&r)).collect();
    for (at, row) in rows.iter().enumerate() {
        if !had.contains(&key(row)) {
            model.insert(at.min(model.row_count()), row.clone());
        }
    }
    for (at, row) in rows.into_iter().enumerate() {
        if model.row_data(at).as_ref() != Some(&row) {
            model.set_row_data(at, row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(ids: &[i32]) -> Vec<TabRow> {
        ids.iter().map(|id| TabRow { id: *id, ..Default::default() }).collect()
    }
    fn ids(rows: impl IntoIterator<Item = TabRow>) -> Vec<(i32, bool)> {
        rows.into_iter().map(|r| (r.id, r.closing)).collect()
    }

    #[test]
    fn closed_tabs_stay_where_they_were() {
        let shown = VecModel::from(rows(&[1, 2, 3, 4]));
        let kept = keep_leaving(&shown, rows(&[2, 4, 5]), &HashSet::from([1, 3]));
        assert_eq!(ids(kept), [(1, true), (2, false), (3, true), (4, false), (5, false)]);
        // Two neighbours closing keep their order.
        let kept = keep_leaving(&shown, rows(&[1, 4]), &HashSet::from([2, 3]));
        assert_eq!(ids(kept), [(1, false), (2, true), (3, true), (4, false)]);
        // Gone for another reason, such as a filter: no ghost.
        assert_eq!(ids(keep_leaving(&shown, rows(&[1]), &HashSet::new())), [(1, false)]);
    }

    #[test]
    fn the_model_follows_insertions_removals_and_moves() {
        let model = VecModel::from(rows(&[1, 2, 3]));
        for wanted in [&[1, 4, 2, 3][..], &[4, 3], &[3, 4], &[5, 3, 6, 4, 7], &[]] {
            update(&model, rows(wanted));
            assert_eq!(model.iter().map(|r| r.id).collect::<Vec<_>>(), wanted);
        }
    }
}
