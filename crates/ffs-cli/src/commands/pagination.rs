// Limit/offset windowing for command outputs (callers, callees, symbol, find).

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Page<T> {
    pub items: Vec<T>,
    pub total: usize,
    pub offset: usize,
    pub has_more: bool,
}

impl<T> Page<T> {
    // offset >= total → empty page; limit == 0 → empty page but has_more if anything
    // remained after offset; otherwise drain offset, truncate to limit.
    pub fn paginate(mut all: Vec<T>, offset: usize, limit: usize) -> Self {
        let total = all.len();
        if offset >= total {
            return Self {
                items: Vec::new(),
                total,
                offset,
                has_more: false,
            };
        }
        all.drain(..offset);
        if limit == 0 {
            return Self {
                items: Vec::new(),
                total,
                offset,
                has_more: !all.is_empty(),
            };
        }
        let has_more = all.len() > limit;
        if has_more {
            all.truncate(limit);
        }
        Self {
            items: all,
            total,
            offset,
            has_more,
        }
    }
}

// One-line "[start-end of total]" footer for human text output. `returned`
// is the number of items shown on this page (separated from `Page<T>` so the
// caller can borrow individual fields without keeping the page itself around).
// Empty pages never render an inverted range: offset past the end prints
// nothing, a limit-0 probe prints an honest hint instead.
//
// Callers whose `total` is exact (e.g. `Page::paginate`, which collected
// everything) use this; callers whose total is only a lower bound because
// the scan stopped at the `offset + limit` cutoff (grep, glob) must use
// `footer_at_least` instead, so a truncated page never presents the bound
// as an exact total.
pub(crate) fn footer(total: usize, offset: usize, returned: usize, has_more: bool) -> String {
    footer_inner(total, offset, returned, has_more, false)
}

// Same as `footer`, but `total` is a lower bound: when more results may
// exist past this page the total renders with a `+` (`[1-3 of 3+]`).
pub(crate) fn footer_at_least(
    total: usize,
    offset: usize,
    returned: usize,
    has_more: bool,
) -> String {
    footer_inner(total, offset, returned, has_more, true)
}

fn footer_inner(
    total: usize,
    offset: usize,
    returned: usize,
    has_more: bool,
    lower_bound: bool,
) -> String {
    if total == 0 {
        return String::new();
    }
    let total_label = if lower_bound && has_more {
        format!("{total}+")
    } else {
        total.to_string()
    };
    if returned == 0 {
        return if has_more {
            format!("[showing 0 of {total_label} — use --limit to page]\n")
        } else {
            String::new()
        };
    }
    let end = offset.saturating_add(returned);
    let mut out = format!("[{}-{} of {}]", offset + 1, end, total_label);
    if has_more {
        out.push_str(&format!(" — next: --offset {end}"));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::{footer, footer_at_least, Page};

    #[test]
    fn first_page_with_limit_smaller_than_total() {
        let p = Page::paginate(vec![1, 2, 3, 4, 5], 0, 3);
        assert_eq!(p.items, vec![1, 2, 3]);
        assert_eq!(p.total, 5);
        assert_eq!(p.offset, 0);
        assert!(p.has_more);
        assert_eq!(p.items.len(), 3);
    }

    #[test]
    fn middle_page_via_offset() {
        let p = Page::paginate(vec![1, 2, 3, 4, 5, 6], 2, 2);
        assert_eq!(p.items, vec![3, 4]);
        assert_eq!(p.total, 6);
        assert_eq!(p.offset, 2);
        assert!(p.has_more);
    }

    #[test]
    fn last_page_clears_has_more() {
        let p = Page::paginate(vec![1, 2, 3], 1, 10);
        assert_eq!(p.items, vec![2, 3]);
        assert_eq!(p.total, 3);
        assert!(!p.has_more);
    }

    #[test]
    fn offset_past_end_returns_empty_no_more() {
        let p: Page<i32> = Page::paginate(vec![1, 2, 3], 10, 5);
        assert!(p.items.is_empty());
        assert_eq!(p.total, 3);
        assert_eq!(p.offset, 10);
        assert!(!p.has_more);
    }

    #[test]
    fn empty_input_is_empty_page() {
        let p: Page<i32> = Page::paginate(Vec::new(), 0, 10);
        assert!(p.items.is_empty());
        assert_eq!(p.total, 0);
        assert!(!p.has_more);
    }

    #[test]
    fn limit_zero_signals_more_when_anything_left() {
        let p = Page::paginate(vec![1, 2, 3], 1, 0);
        assert!(p.items.is_empty());
        assert_eq!(p.total, 3);
        assert_eq!(p.offset, 1);
        assert!(p.has_more);
    }

    #[test]
    fn limit_equal_to_remaining_clears_has_more() {
        let p = Page::paginate(vec![1, 2, 3, 4], 1, 3);
        assert_eq!(p.items, vec![2, 3, 4]);
        assert!(!p.has_more);
    }

    #[test]
    fn footer_renders_range_and_next_offset() {
        let s = footer(10, 0, 3, true);
        assert!(s.starts_with("[1-3 of 10]"));
        assert!(s.contains("--offset 3"));
    }

    #[test]
    fn footer_omits_next_when_no_more() {
        let s = footer(3, 0, 3, false);
        assert!(s.starts_with("[1-3 of 3]"));
        assert!(!s.contains("--offset"));
    }

    #[test]
    fn footer_empty_when_total_zero() {
        assert!(footer(0, 0, 0, false).is_empty());
    }

    #[test]
    fn footer_offset_at_end_prints_nothing() {
        // offset >= total → empty page at the end → no footer line.
        assert!(footer(5, 5, 0, false).is_empty());
        assert!(footer(21, 999, 0, false).is_empty());
    }

    #[test]
    fn footer_limit_zero_prints_honest_hint() {
        let s = footer(21, 0, 0, true);
        assert_eq!(s, "[showing 0 of 21 — use --limit to page]\n");
        assert!(!s.starts_with("[1-0"));
    }

    #[test]
    fn footer_at_least_marks_truncated_total_with_plus() {
        assert_eq!(
            footer_at_least(3, 0, 3, true),
            "[1-3 of 3+] — next: --offset 3\n"
        );
        assert_eq!(footer_at_least(3, 0, 3, false), "[1-3 of 3]\n");
        assert_eq!(
            footer_at_least(3, 0, 0, true),
            "[showing 0 of 3+ — use --limit to page]\n"
        );
    }
}
