//! #24：每次执行独立的取消控制。排队取消不能触碰其他 SQL，结束必须等待带外取消返回，防止迟到 KILL 误伤后续查询。

use crate::CheckedCancelHandle;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU8, Ordering}};

#[derive(Clone)]
pub struct QueryCancel(Arc<Inner>);

struct Inner {
    requested: AtomicBool,
    in_flight: AtomicBool,
    phase: AtomicU8,
    handle: Mutex<Option<CheckedCancelHandle>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase { Queued, Running, Finished }

impl Default for QueryCancel {
    fn default() -> Self { Self(Arc::new(Inner { requested: AtomicBool::new(false), in_flight: AtomicBool::new(false), phase: AtomicU8::new(0), handle: Mutex::new(None) })) }
}

impl QueryCancel {
    pub fn same_request(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
    pub fn phase(&self) -> Phase { match self.0.phase.load(Ordering::Acquire) { 0 => Phase::Queued, 1 => Phase::Running, _ => Phase::Finished } }
    pub fn requested(&self) -> bool { self.0.requested.load(Ordering::Acquire) }
    pub fn in_flight(&self) -> bool { self.0.in_flight.load(Ordering::Acquire) }

    pub fn start(&self, handle: CheckedCancelHandle) -> bool {
        let mut current = self.0.handle.lock().unwrap();
        if self.requested() || self.0.phase.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return false;
        }
        *current = Some(handle);
        true
    }

    // 仅登记请求，不在 UI 线程取网络锁或做网络调用。
    pub fn request(&self) -> bool {
        if self.phase() == Phase::Finished { return false; }
        self.0.requested.store(true, Ordering::Release);
        !self.0.in_flight.swap(true, Ordering::AcqRel)
    }

    pub fn invoke(&self) -> Result<(), String> {
        let handle = self.0.handle.lock().unwrap();
        let result = handle.as_ref().map_or(Ok(()), |handle| handle());
        self.0.in_flight.store(false, Ordering::Release);
        result
    }

    /// 只在仍排队时立即取消；与 Worker 领取任务使用同一原子阶段，不能抢走正在执行的 SQL。
    pub fn cancel_queued(&self) -> bool {
        self.0.requested.store(true, Ordering::Release);
        self.0.phase.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    pub fn prepare_retry(&self) {
        let mut handle = self.0.handle.lock().unwrap();
        *handle = None;
        self.0.phase.store(0, Ordering::Release);
    }

    pub fn finish(&self) {
        let mut handle = self.0.handle.lock().unwrap();
        *handle = None;
        self.0.phase.store(2, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, mpsc::channel};
    use std::time::Duration;

    #[test]
    fn queued_cancel_prevents_execution() {
        let control = QueryCancel::default();
        assert!(control.request());
        assert_eq!(control.invoke(), Ok(()));
        assert!(!control.start(Arc::new(|| panic!("排队任务不应调用驱动取消"))));
    }

    #[test]
    fn immediate_queued_cancel_and_worker_start_are_mutually_exclusive() {
        let queued = QueryCancel::default();
        assert!(queued.cancel_queued());
        assert!(!queued.start(Arc::new(|| Ok(()))));
        let running = QueryCancel::default();
        assert!(running.start(Arc::new(|| Ok(()))));
        assert!(!running.cancel_queued());
        assert_eq!(running.phase(), Phase::Running);
    }

    #[test]
    fn retry_never_restarts_cancelled_query() {
        let control = QueryCancel::default();
        assert!(control.start(Arc::new(|| Ok(()))));
        control.request();
        control.invoke().unwrap();
        control.prepare_retry();
        assert!(!control.start(Arc::new(|| panic!("不能重试已取消 SQL"))));
    }

    #[test]
    fn late_cancel_cannot_call_old_handle() {
        let count = Arc::new(AtomicUsize::new(0));
        let control = QueryCancel::default();
        let calls = count.clone();
        assert!(control.start(Arc::new(move || { calls.fetch_add(1, Ordering::SeqCst); Ok(()) })));
        control.finish();
        assert!(!control.request(), "结束后的请求应忽略");
        assert_eq!(control.invoke(), Ok(()));
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn failed_cancel_can_retry_but_pending_cancel_is_not_duplicated() {
        let control = QueryCancel::default();
        control.start(Arc::new(|| Err("取消失败".into())));
        assert!(control.request());
        assert!(!control.request());
        assert_eq!(control.invoke(), Err("取消失败".into()));
        assert!(control.request());
        assert_eq!(control.invoke(), Err("取消失败".into()));
    }

    #[test]
    fn each_execution_has_a_distinct_identity() {
        let first = QueryCancel::default();
        assert!(first.same_request(&first.clone()));
        assert!(!first.same_request(&QueryCancel::default()));
    }

    #[test]
    fn default_checked_driver_entry_preserves_legacy_cancel() {
        struct LegacyDriver(Arc<AtomicUsize>);
        impl crate::Driver for LegacyDriver {
            fn dialect(&self) -> sqlkit::Dialect { sqlkit::Dialect::Sqlite }
            fn ping(&mut self) -> Result<(), String> { Ok(()) }
            fn schema(&mut self, _: &crate::SchemaPath) -> Result<Vec<crate::SchemaNode>, String> { Ok(vec![]) }
            fn execute(&mut self, _: &str, _: &mut dyn FnMut(crate::ExecEvent) -> bool) -> Result<crate::ExecSummary, String> { Ok(Default::default()) }
            fn cancel_handle(&self) -> crate::CancelHandle {
                let count = self.0.clone();
                Arc::new(move || { count.fetch_add(1, Ordering::SeqCst); })
            }
        }
        let count = Arc::new(AtomicUsize::new(0));
        let driver: Box<dyn crate::Driver> = Box::new(LegacyDriver(count.clone()));
        driver.checked_cancel_handle()().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn finish_waits_for_in_flight_cancel() {
        let control = QueryCancel::default();
        let (entered_tx, entered_rx) = channel();
        let (release_tx, release_rx) = channel();
        let release_rx = Mutex::new(release_rx);
        control.start(Arc::new(move || { entered_tx.send(()).unwrap(); release_rx.lock().unwrap().recv().unwrap(); Ok(()) }));
        control.request();
        let cancelling = control.clone();
        let cancel_thread = std::thread::spawn(move || cancelling.invoke());
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let finishing = control.clone();
        let (finished_tx, finished_rx) = channel();
        let finish_thread = std::thread::spawn(move || { finishing.finish(); finished_tx.send(()).unwrap(); });
        assert!(finished_rx.recv_timeout(Duration::from_millis(30)).is_err());
        release_tx.send(()).unwrap();
        assert_eq!(cancel_thread.join().unwrap(), Ok(()));
        finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        finish_thread.join().unwrap();
        assert_eq!(control.phase(), Phase::Finished);
    }
}
