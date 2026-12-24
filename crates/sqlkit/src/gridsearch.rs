//! 结果内搜索：在已加载的结果行里找出包含关键字的单元格，并支持「下一个 / 上一个」循环跳转。
//!
//! 为什么单独测：错了在界面上就是「搜到的数量不对」「按下一个跳回同一格」「到末尾不回绕」。
//! 与服务端过滤不同，这里只搜内存里已有的行，不会再发查询。

/// 搜索选项
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchOpts {
    /// 区分大小写（默认不区分）
    pub case_sensitive: bool,
}

/// 在 `rows × cols` 的网格里找匹配的单元格，按「先行后列」排序返回 `(行, 列)`。
/// `text_at` 返回该格要参与搜索的文本；返回 `None` 表示该格不可搜索（NULL、二进制、尚未加载）。
/// `cols` 只传要搜的列（隐藏列不搜），顺序即返回顺序。
/// `text_at` 可以返回借用的文本（`&str` / `Cow`）：百万行级每格都分配一个 `String` 是搜索的主要开销之一。
pub fn find_matches<F, T>(rows: usize, cols: &[usize], text_at: F, needle: &str, opts: SearchOpts) -> Vec<(usize, usize)>
where
    F: Fn(usize, usize) -> Option<T>,
    T: AsRef<str>,
{
    if needle.is_empty() {
        return Vec::new();
    }
    let needle_l = if opts.case_sensitive { needle.to_string() } else { needle.to_lowercase() };
    let needle_ascii = needle_l.is_ascii();
    let mut out = Vec::new();
    for r in 0..rows {
        for &c in cols {
            let Some(t) = text_at(r, c) else { continue };
            let t = t.as_ref();
            let hit = if opts.case_sensitive { t.contains(&needle_l) } else { contains_ignore_case(t, &needle_l, needle_ascii) };
            if hit {
                out.push((r, c));
            }
        }
    }
    out
}

/// 不区分大小写的子串判断，`needle_l` 已转小写。
/// 为什么有快路径（12-14 实测）：100 万行 × 5 列搜索时，每格 `to_lowercase()` 分配一次，整轮 735 ms，输入每个字符都卡一下。
/// 关键字和单元格都是 ASCII（绝大多数数据）时按字节比较，不分配；任一方含非 ASCII 走原来的 Unicode 折叠
/// （不能一律走快路径：开尔文符号 K 转小写后是 ASCII 的 k，原行为能搜到）。
fn contains_ignore_case(hay: &str, needle_l: &str, needle_ascii: bool) -> bool {
    if !(needle_ascii && hay.is_ascii()) {
        return hay.to_lowercase().contains(needle_l);
    }
    let (h, n) = (hay.as_bytes(), needle_l.as_bytes());
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// 方向
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Next,
    Prev,
}

/// 从当前位置 `cur`（匹配列表里的下标，`None` 表示还没选中）移到下一个 / 上一个，到头回绕。
/// 没有匹配返回 `None`。
pub fn step(len: usize, cur: Option<usize>, dir: Dir) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (cur, dir) {
        (None, Dir::Next) => 0,
        (None, Dir::Prev) => len - 1,
        (Some(i), Dir::Next) => (i + 1) % len,
        (Some(i), Dir::Prev) => (i + len - 1) % len,
    })
}

/// 刷新结果集后，尽量留在原来的匹配附近：选第一个位置不早于 `(row, col)` 的匹配；都早于则回到 0。
pub fn reanchor(matches: &[(usize, usize)], row: usize, col: usize) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    Some(matches.iter().position(|&m| m >= (row, col)).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Vec<Vec<Option<&'static str>>> {
        vec![
            vec![Some("Alice"), Some("alice@x.com"), None],
            vec![Some("Bob"), Some("ALICE's friend"), Some("7")],
            vec![Some("Carol"), Some("c@x.com"), Some("alicia")],
        ]
    }

    fn run(needle: &str, cols: &[usize], opts: SearchOpts) -> Vec<(usize, usize)> {
        let g = grid();
        find_matches(g.len(), cols, |r, c| g[r][c].map(str::to_string), needle, opts)
    }

    #[test]
    fn empty_needle_matches_nothing() {
        assert!(run("", &[0, 1, 2], SearchOpts::default()).is_empty());
    }

    #[test]
    fn default_is_case_insensitive_and_row_major() {
        assert_eq!(run("alic", &[0, 1, 2], SearchOpts::default()), vec![(0, 0), (0, 1), (1, 1), (2, 2)]);
    }

    #[test]
    fn case_sensitive_option_narrows() {
        let o = SearchOpts { case_sensitive: true };
        assert_eq!(run("Alic", &[0, 1, 2], o), vec![(0, 0)]);
        assert_eq!(run("ALIC", &[0, 1, 2], o), vec![(1, 1)]);
    }

    #[test]
    fn null_cells_and_unlisted_columns_are_not_searched() {
        // 第 2 列在 (0,2) 是 None，不参与；只搜第 1 列时看不到第 2 列的命中
        assert_eq!(run("alic", &[1], SearchOpts::default()), vec![(0, 1), (1, 1)]);
    }

    #[test]
    fn column_order_follows_the_given_order() {
        // 固定列在前时，同一行里先报固定列
        assert_eq!(run("alic", &[1, 0], SearchOpts::default())[..2], [(0, 1), (0, 0)]);
    }

    #[test]
    fn unicode_case_folding_works() {
        let g = vec![vec![Some("ÄPFEL".to_string())]];
        let m = find_matches(1, &[0], |r, c| g[r][c].clone(), "äpf", SearchOpts::default());
        assert_eq!(m, vec![(0, 0)]);
    }

    #[test]
    fn ascii_fast_path_agrees_with_unicode_folding() {
        // 快路径只能更快，不能改结果：逐对比较「原来的做法」
        let hays = ["", "a", "Alice", "ALICE's friend", "xxALIxx", "ÄPFEL", "straße", "İstanbul", "\u{212A}elvin", "kelvin", "日本語 Alice", "tail ali"];
        let needles = ["a", "ali", "ALI", "ice", "e", "ß", "ss", "äpf", "k", "kelvin", "语", "zzz", "alice's friend!!"];
        for h in hays {
            for n in needles {
                let nl = n.to_lowercase();
                let want = h.to_lowercase().contains(&nl);
                assert_eq!(contains_ignore_case(h, &nl, nl.is_ascii()), want, "hay={h:?} needle={n:?}");
            }
        }
    }

    #[test]
    fn kelvin_sign_still_matches_ascii_k() {
        let g = [[Some("\u{212A}elvin".to_string())]];
        assert_eq!(find_matches(1, &[0], |r, c| g[r][c].clone(), "kelvin", SearchOpts::default()), vec![(0, 0)]);
    }

    #[test]
    fn step_wraps_in_both_directions() {
        assert_eq!(step(0, None, Dir::Next), None);
        assert_eq!(step(3, None, Dir::Next), Some(0));
        assert_eq!(step(3, None, Dir::Prev), Some(2));
        assert_eq!(step(3, Some(2), Dir::Next), Some(0));
        assert_eq!(step(3, Some(0), Dir::Prev), Some(2));
        assert_eq!(step(3, Some(1), Dir::Next), Some(2));
        assert_eq!(step(1, Some(0), Dir::Next), Some(0));
    }

    #[test]
    fn reanchor_keeps_position_or_wraps_to_start() {
        let m = [(1, 0), (3, 2), (5, 1)];
        assert_eq!(reanchor(&m, 3, 2), Some(1));
        assert_eq!(reanchor(&m, 3, 3), Some(2));
        assert_eq!(reanchor(&m, 9, 0), Some(0));
        assert_eq!(reanchor(&[], 0, 0), None);
    }
}
