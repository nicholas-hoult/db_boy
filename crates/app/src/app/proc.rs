//! 终止会话：在进程列表（本程序生成的 PG / MySQL 进程列表）里选中一行，确认后终止那个会话。
//! 会话号只接受严格的正整数（sqlkit::inspect::parse_session_id），只读连接不允许（AccessMode::allows_kill，
//! 因为 `SELECT pg_terminate_backend()` 在语句分类里是读语句，拦不住）。

use sqlkit::inspect;

use super::*;

pub(super) struct KillState {
    pub conn: String,
    pub origin: usize,
    pub id: i64,
    pub user: String,
    pub query: String,
    pub sql: String,
}

impl Shell {
    /// 当前标签页选中行对应的会话（不是进程列表或没选中返回 None）
    pub(super) fn selected_session(&self, ix: usize, cx: &App) -> Option<(i64, String, String)> {
        let t = self.tabs.get(ix)?;
        let row = t.selected?;
        let (names, vals) = self.row_values(ix, row, cx)?;
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let idc = inspect::process_id_column(&refs)?;
        let id = inspect::parse_session_id(&vals.get(idc)?.display())?;
        let pick = |name: &str| names.iter().position(|n| n.eq_ignore_ascii_case(name)).and_then(|i| vals.get(i)).map(|v| v.display()).unwrap_or_default();
        Some((id, pick("user"), pick("query")))
    }

    pub(super) fn open_kill(&mut self, cx: &mut Context<Self>) {
        let ix = self.active;
        let Some((id, user, query)) = self.selected_session(ix, cx) else { return };
        let Some(conn) = self.tab_conn(ix) else { return };
        let Some(cfg) = self.connections.iter().find(|c| c.id == conn) else { return };
        if !cfg.access.allows_kill() {
            self.toast = Some(self.t("proc.kill_blocked").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        }
        let d = match cfg.engine {
            Engine::Postgres => sqlkit::Dialect::Postgres,
            Engine::Mysql => sqlkit::Dialect::Mysql,
            _ => return,
        };
        let Some(sql) = inspect::kill_sql(d, id) else { return };
        self.modal = Modal::Kill(Box::new(KillState { conn, origin: ix, id, user, query, sql }));
        cx.notify();
    }

    fn confirm_kill(&mut self, cx: &mut Context<Self>) {
        let Modal::Kill(k) = std::mem::replace(&mut self.modal, Modal::None) else { return };
        // 提交前再核对一次权限（弹窗开着时连接设置可能被改）
        let allowed = self.connections.iter().find(|c| c.id == k.conn).is_some_and(|c| c.access.allows_kill());
        if !allowed {
            self.toast = Some(self.t("proc.kill_blocked").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        }
        if let Some(s) = self.sessions.get(&k.conn) {
            self.kill_state = Some((k.origin, false));
            let _ = s.worker.tx.send(Cmd::Execute { tab: 0, sql: k.sql.clone(), limit: 1, cancel: QueryCancel::default() });
        }
        cx.notify();
    }

    /// 终止语句的结果：PG 的 `pg_terminate_backend` 失败时返回 false 而不是报错，要看那个布尔值
    pub(super) fn kill_rows(&mut self, rows: &[Vec<core_db::Value>]) {
        if let Some((_, failed)) = &mut self.kill_state {
            if rows.first().and_then(|r| r.first()).is_some_and(|v| matches!(v, core_db::Value::Bool(false))) {
                *failed = true;
            }
        }
    }

    pub(super) fn after_kill(&mut self, result: Result<ExecSummary, String>, cx: &mut Context<Self>) {
        let (origin, failed) = self.kill_state.take().unwrap_or((self.active, false));
        match result {
            Ok(_) if !failed => {
                self.toast = Some(self.t("proc.killed").to_string());
                self.toast_ok = true;
                self.requery(origin, cx);
            }
            Ok(_) => {
                self.toast = Some(self.t("proc.kill_failed").to_string());
                self.toast_ok = false;
            }
            Err(e) => {
                self.toast = Some(e);
                self.toast_ok = false;
            }
        }
        cx.notify();
    }

    pub(super) fn render_kill(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Kill(k) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(h_flex().gap_2().items_center().text_color(theme.danger).child(Icon::new(IconName::TriangleAlert).size_5()).child(div().font_weight(FontWeight::SEMIBOLD).child(self.t("proc.kill_title"))))
            .child(div().text_sm().text_color(theme.muted_foreground).child(self.t("proc.kill_hint")))
            .child(
                v_flex()
                    .p_3()
                    .gap_1()
                    .rounded_md()
                    .bg(theme.muted)
                    .font_family(theme.mono_font_family.clone())
                    .text_sm()
                    .child(format!("{}  ·  {}", k.id, if k.user.is_empty() { "-" } else { &k.user }))
                    .child(div().text_color(theme.muted_foreground).child(if k.query.is_empty() { "-".to_string() } else { k.query.chars().take(200).collect() })),
            )
            .child(div().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(k.sql.clone()));
        let footer = h_flex()
            .gap_2()
            .justify_end()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(Button::new("k-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            })))
            .child(Button::new("k-run").danger().small().label(self.t("proc.kill")).on_click(cx.listener(|this, _, _, cx| this.confirm_kill(cx))));
        Some(self.overlay_with_footer(window, cx, 520., body, footer).into_any_element())
    }
}
