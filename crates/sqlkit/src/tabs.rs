//! 关闭标签页的下标计算：关一个 / 关其他 / 关右侧，以及关完后该选中哪个（#1 标签页右键菜单）。
//!
//! 为什么单独测：下标算错的后果是「关掉了不该关的标签」（未保存的 SQL 丢了）或「选中的标签错位 / 越界 panic」。
//! 最容易错的是活动标签在被关闭范围内、或在目标标签之前 / 之后时，关完后它的新下标。无 IO，无 UI 依赖。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseMode {
    /// 只关目标这一个
    This,
    /// 关掉目标以外的所有
    Others,
    /// 关掉目标右边的所有
    Right,
}

/// 返回 (保留下来的标签下标（升序）, 关闭后活动标签在保留列表里的位置)。
/// 全部关完（只剩一个标签还被关掉）时保留列表为空，位置为 0，由调用方新建一个空标签。
/// `target` 越界返回 None（什么都不做）。
pub fn close_plan(len: usize, target: usize, active: usize, mode: CloseMode) -> Option<(Vec<usize>, usize)> {
    if target >= len {
        return None;
    }
    let active = active.min(len - 1);
    let keep: Vec<usize> = match mode {
        CloseMode::This => (0..len).filter(|&i| i != target).collect(),
        CloseMode::Others => vec![target],
        CloseMode::Right => (0..=target).collect(),
    };
    if keep.is_empty() {
        return Some((keep, 0));
    }
    // 活动标签还在 → 找它的新位置；被关掉了 → 选关闭位置上顶替它的那个（没有就选最后一个）
    let pos = match keep.iter().position(|&i| i == active) {
        Some(p) => p,
        None => keep.iter().position(|&i| i > active).unwrap_or(keep.len() - 1),
    };
    Some((keep, pos))
}

#[cfg(test)]
mod tests {
    use super::*;
    use CloseMode::*;

    #[test]
    fn closing_one_tab_keeps_the_rest_in_order() {
        assert_eq!(close_plan(4, 1, 0, This), Some((vec![0, 2, 3], 0)));
        assert_eq!(close_plan(4, 3, 0, This), Some((vec![0, 1, 2], 0)));
    }

    #[test]
    fn closing_the_active_tab_selects_the_one_that_takes_its_place() {
        // 关掉活动的中间标签：后面的标签顶上来，选它
        assert_eq!(close_plan(4, 1, 1, This), Some((vec![0, 2, 3], 1)));
        // 关掉活动的最后一个：选新的最后一个
        assert_eq!(close_plan(4, 3, 3, This), Some((vec![0, 1, 2], 2)));
        // 关掉活动的第一个
        assert_eq!(close_plan(3, 0, 0, This), Some((vec![1, 2], 0)));
    }

    #[test]
    fn closing_a_tab_before_the_active_one_shifts_its_position() {
        // 活动是 3，关掉 1：活动标签的新位置是 2
        assert_eq!(close_plan(5, 1, 3, This), Some((vec![0, 2, 3, 4], 2)));
        // 关掉活动之后的标签：位置不变
        assert_eq!(close_plan(5, 4, 3, This), Some((vec![0, 1, 2, 3], 3)));
    }

    #[test]
    fn closing_the_only_tab_leaves_nothing_for_the_caller_to_replace() {
        assert_eq!(close_plan(1, 0, 0, This), Some((vec![], 0)));
    }

    #[test]
    fn close_others_keeps_only_the_target_and_selects_it() {
        assert_eq!(close_plan(5, 2, 4, Others), Some((vec![2], 0)));
        assert_eq!(close_plan(1, 0, 0, Others), Some((vec![0], 0)));
    }

    #[test]
    fn close_right_keeps_everything_up_to_the_target() {
        assert_eq!(close_plan(5, 2, 0, Right), Some((vec![0, 1, 2], 0)));
        // 活动标签在被关闭的右侧：选中目标（最后保留的那个）
        assert_eq!(close_plan(5, 2, 4, Right), Some((vec![0, 1, 2], 2)));
        // 目标就是最后一个：什么都不关
        assert_eq!(close_plan(3, 2, 1, Right), Some((vec![0, 1, 2], 1)));
    }

    #[test]
    fn out_of_range_target_does_nothing_and_a_stale_active_index_does_not_panic() {
        assert_eq!(close_plan(3, 3, 0, This), None);
        assert_eq!(close_plan(0, 0, 0, This), None);
        // 活动下标已经越界（比如刚关过标签）：按最后一个处理，不 panic
        assert_eq!(close_plan(3, 0, 99, This), Some((vec![1, 2], 1)));
    }
}
