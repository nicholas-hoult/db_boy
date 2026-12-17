//! 读行时何时把已攒的行交给界面。
//!
//! 单独测的原因：驱动只在攒满固定行数时才回调 sink，而取消是在 sink 里被发现的。
//! 行数不够（如 LIMIT 1000）或每行很慢时，攒批期间点“停止”没有任何反应，
//! UI 上就是查询一直卡在“停止”。加上时间条件后，取消最迟约一个间隔内被发现。

use std::time::Duration;

/// 攒够这么多行就交一批
pub const FLUSH_ROWS: usize = 2000;
/// 距上次交付超过这个时间，有行就交一批（同时也是取消的最长发现延迟）
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(200);

/// `rows` 是尚未交付的行数，`since_last_flush` 是距上次交付（或开始读）的时间。
pub fn should_flush(rows: usize, since_last_flush: Duration) -> bool {
    rows >= FLUSH_ROWS || (rows > 0 && since_last_flush >= FLUSH_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn flushes_when_row_count_reaches_limit() {
        assert!(should_flush(FLUSH_ROWS, ms(0)));
        assert!(should_flush(FLUSH_ROWS + 1, ms(0)));
    }

    #[test]
    fn keeps_buffering_when_few_rows_and_recent() {
        assert!(!should_flush(1, ms(0)));
        assert!(!should_flush(FLUSH_ROWS - 1, FLUSH_INTERVAL - ms(1)));
    }

    #[test]
    fn flushes_slow_trickle_by_time() {
        // 慢速读行：行数远不到上限，但已超过间隔，必须交出去让取消有机会被发现
        assert!(should_flush(1, FLUSH_INTERVAL));
        assert!(should_flush(37, FLUSH_INTERVAL + ms(500)));
    }

    #[test]
    fn never_flushes_empty_batch() {
        assert!(!should_flush(0, Duration::from_secs(60)));
    }
}
