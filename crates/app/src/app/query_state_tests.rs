//! #24：工作线程已退出时，入队失败不能留下永久的“停止”状态。
//! 使用真实标签状态及标准库通道，不访问数据库；同时保护成功入队不能被假装执行完成。

use super::{ConnState, Modal, Session, Shell};
use crate::worker::{self, Cmd, Event, Worker};
use core_db::{ConnectionConfig, Engine};
use gpui_kit::component::input::InputState;
use gpui_kit::{Context, Entity, Modifiers, Render, ScrollHandle, Task, TestAppContext, Window, div, point, px};
use gpui_kit::prelude::*;
use i18n::Lang;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::channel;
use store::Store;

pub(super) fn fixture_shell(name: &str, group: &str, window: &mut Window, cx: &mut Context<Shell>) -> Shell {
    let store = Store::open(":memory:", Box::new(store::MemorySecrets::default())).unwrap();
    let (events_tx, events_rx) = channel();
    let search = cx.new(|cx| InputState::new(window, cx));
    let mut connection = ConnectionConfig::new("fixture", name, Engine::Mysql);
    connection.group = group.into();
    Shell {
        store,
        lang: Lang::ZhCn,
        theme_id: "db_boy-dark".into(),
        events_tx,
        events_rx,
        connections: vec![connection],
        sessions: HashMap::new(),
        expanded: HashSet::new(),
        collapsed_groups: HashSet::new(),
        children: HashMap::new(),
        tabs: vec![],
        active: 0,
        next_tab: 1,
        modal: Modal::None,
        search,
        toast: None,
        toast_ok: false,
        last_sql: HashMap::new(),
        search_cache: String::new(),
        pending_filter_clear: None,
        find: None,
        find_open: false,
        find_case: false,
        find_sub: None,
        param_memory: HashMap::new(),
        params_ready: None,
        pending_params: None,
        kill_state: None,
        refilter_after_clear: None,
        modal_was_open: false,
        update_origin: None,
        defs_wait: HashMap::new(),
        next_token: 1,
        pending_tabs: vec![],
        pending_design: None,
        explain_next: false,
        explain_tab: None,
        autorun: None,
        palette_sel: 0,
        palette_scroll: ScrollHandle::new(),
        toast_seen: None,
        last_session: String::new(),
        last_session_check: std::time::Instant::now(),
        last_tick: std::time::Instant::now(),
        lang_refresh: false,
        transfer_stats: None,
        picked: None,
        import_rows: 0,
        import_conn: None,
        edit: None,
        detail_open: false,
        focus: cx.focus_handle(),
        _poll: Task::ready(()),
    }
}

#[gpui_kit::test]
fn closed_worker_does_not_leave_query_running(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (shell, _) = cx.add_window_view(|window, cx| {
        let mut shell = fixture_shell("shop", "", window, cx);
        shell.new_tab(Some("fixture".into()), "select 1", window, cx);
        let (tx, rx) = channel::<Cmd>();
        drop(rx);
        shell.sessions.insert("fixture".into(), Session { worker: Worker { tx, cancel: None }, state: ConnState::Ready });
        shell.tabs[0].queue.push_back("select 2".into());
        shell.dispatch(0, "select 1".into(), cx);
        shell
    });
    shell.read_with(cx, |shell, _| {
        assert!(!shell.tabs[0].running, "工作线程已退出，却永久显示停止");
        assert!(shell.tabs[0].started.is_none());
        assert!(shell.tabs[0].error.is_some(), "入队失败必须显示连接错误");
        assert!(shell.tabs[0].queue.is_empty(), "失败后不能保留后续语句");
        assert!(matches!(shell.sessions["fixture"].state, ConnState::Failed(_)), "失效连接必须允许重新连接");
    });
}

// #24：同连接的两个标签串行执行。停止排队标签不能杀正在跑的标签，也不能让已取消语句随后执行。
#[gpui_kit::test]
fn stopping_queued_tab_does_not_cancel_running_tab(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (shell, _) = cx.add_window_view(|window, cx| {
        let mut shell = fixture_shell("shop", "", window, cx);
        let cfg = core_db::ConnectionConfig::new("fixture", "fixture", core_db::Engine::Sqlite);
        let mut cfg = cfg;
        cfg.database = ":memory:".into();
        shell.sessions.insert("fixture".into(), Session { worker: worker::spawn(cfg, shell.events_tx.clone()), state: ConnState::Connecting });
        shell.new_tab(Some("fixture".into()), "select 1", window, cx);
        shell.new_tab(Some("fixture".into()), "select 2", window, cx);
        shell
    });
    shell.update(cx, |shell, _| {
        let Event::Connected { cancel, .. } = shell.events_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() else { panic!("应连接内存库") };
        let session = shell.sessions.get_mut("fixture").unwrap();
        session.state = ConnState::Ready;
        session.worker.cancel = Some(cancel);
    });
    shell.update(cx, |shell, cx| shell.dispatch(0, "with recursive c(x) as (select 1 union all select x+1 from c where x<100000000) select sum(x) from c".into(), cx));
    shell.update(cx, |shell, _| {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if matches!(shell.events_rx.recv_timeout(std::time::Duration::from_millis(100)).unwrap(), Event::Columns { tab: 1, .. }) { break; }
            assert!(std::time::Instant::now() < until);
        }
    });
    shell.update(cx, |shell, cx| shell.dispatch(1, "select 2".into(), cx));
    shell.update(cx, |shell, _| {
        shell.stop(1);
        assert!(!shell.tabs[1].running, "排队任务应立即取消，不等前一个长查询结束");
        assert!(shell.tabs[1].cancelled);
    });
    let (first_done, second_rows) = shell.update(cx, |shell, _| {
        let mut first_done = false;
        let mut second_rows = false;
        let until = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while std::time::Instant::now() < until {
            if let Ok(event) = shell.events_rx.recv_timeout(std::time::Duration::from_millis(10)) {
                match event {
                    Event::Done { tab: 1, .. } => first_done = true,
                    Event::Rows { tab: 2, .. } => second_rows = true,
                    _ => {}
                }
            }
        }
        // 结束自己的测试长查询，避免后台线程泄漏。
        shell.stop(0);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut cleanup_done = false;
        while std::time::Instant::now() < until && !cleanup_done {
            if let Ok(event) = shell.events_rx.recv_timeout(std::time::Duration::from_millis(20)) {
                match event {
                    Event::Done { tab: 1, .. } => cleanup_done = true,
                    Event::Rows { tab: 2, .. } => second_rows = true,
                    _ => {}
                }
            }
        }
        assert!(cleanup_done, "运行中查询的停止也必须生效");
        (first_done, second_rows)
    });
    eprintln!("QUEUED_CANCEL first_done={first_done} second_rows={second_rows}");
    assert!(!first_done, "停止第二个排队标签，错误地取消了第一个标签");
    assert!(!second_rows, "被停止的排队 SQL 仍然执行了");
}

#[gpui_kit::test]
fn cancel_failure_is_visible_and_old_result_cannot_affect_next_query(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (shell, _) = cx.add_window_view(|window, cx| {
        let mut shell = fixture_shell("shop", "", window, cx);
        shell.new_tab(Some("fixture".into()), "select 1", window, cx);
        let control = core_db::query_cancel::QueryCancel::default();
        control.start(std::sync::Arc::new(|| Err("KILL 被拒绝".into())));
        shell.tabs[0].running = true;
        shell.tabs[0].cancel = Some(control);
        shell.stop(0);
        shell
    });
    shell.update(cx, |shell, cx| {
        let event = shell.events_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        let Event::CancelResult { tab, cancel, result } = event else { panic!("需要取消结果") };
        shell.events_tx.send(Event::CancelResult { tab, cancel: cancel.clone(), result }).unwrap();
        shell.drain(cx);
        assert!(shell.tabs[0].running, "失败不是已停止");
        assert!(!shell.tabs[0].cancel_pending, "取消失败应允许重试");
        assert_eq!(shell.tabs[0].cancel_error.as_deref(), Some("KILL 被拒绝"));
        assert!(shell.toast.as_deref().unwrap().contains("取消失败"));
        // 模拟下一次执行后，旧取消结果和旧 Done 迟到。
        shell.tabs[0].cancel = Some(core_db::query_cancel::QueryCancel::default());
        shell.tabs[0].cancel_error = None;
        shell.events_tx.send(Event::CancelResult { tab, cancel: cancel.clone(), result: Err("旧错误".into()) }).unwrap();
        shell.events_tx.send(Event::Done { tab, cancel, result: Ok(core_db::ExecSummary::default()), elapsed_ms: 1, truncated: false }).unwrap();
        shell.drain(cx);
        assert!(shell.tabs[0].running);
        assert!(shell.tabs[0].cancel_error.is_none());
    });
}

struct StopFixture { shell: Entity<super::Shell> }
impl Render for StopFixture {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().w(px(900.)).h(px(60.)).child(self.shell.update(cx, |shell, cx| shell.render_toolbar(cx).into_any_element()))
    }
}

#[gpui_kit::test]
fn stop_button_cancels_queued_query_with_real_mouse_click(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (tx, _rx) = channel::<Cmd>();
    let (fixture, visual) = cx.add_window_view(|window, cx| {
        let shell = cx.new(|cx| {
            let mut shell = fixture_shell("shop", "", window, cx);
            shell.new_tab(Some("fixture".into()), "select 1", window, cx);
            shell.sessions.insert("fixture".into(), Session { worker: Worker { tx, cancel: None }, state: ConnState::Ready });
            shell.dispatch(0, "select 1".into(), cx);
            shell
        });
        StopFixture { shell }
    });
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.simulate_click(point(px(35.), px(20.)), Modifiers::default());
    fixture.read_with(visual, |fixture, cx| {
        assert!(!fixture.shell.read(cx).tabs[0].running);
        assert!(fixture.shell.read(cx).tabs[0].cancelled);
    });
}

#[gpui_kit::test]
fn accepted_query_keeps_running_until_worker_finishes(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (tx, rx) = channel::<Cmd>();
    let (shell, _) = cx.add_window_view(|window: &mut Window, cx| {
        let mut shell = fixture_shell("shop", "", window, cx);
        shell.new_tab(Some("fixture".into()), "select 1", window, cx);
        shell.sessions.insert("fixture".into(), Session { worker: Worker { tx, cancel: None }, state: ConnState::Ready });
        shell.dispatch(0, "select 1".into(), cx);
        shell
    });
    assert!(matches!(rx.try_recv().unwrap(), Cmd::Execute { tab: 1, .. }));
    shell.read_with(cx, |shell, _| {
        assert!(shell.tabs[0].running);
        assert!(shell.tabs[0].started.is_none(), "尚未被 Worker 领取时应保持排队状态");
        assert_eq!(shell.tabs[0].cancel.as_ref().unwrap().phase(), core_db::query_cancel::Phase::Queued);
        assert!(shell.tabs[0].error.is_none());
        assert!(matches!(shell.modal, Modal::None));
    });
}
