//! 数据比对的界面接线（比较与生成语句的纯逻辑在 sqlkit::datadiff，已单测并在真实 SQLite 上往返验证）。
//! 只「生成同步语句并放进新标签页」，由用户按 ⌘↵ 执行——走原有的访问模式拦截与破坏性确认。

use sqlkit::datadiff::{self, DataDiff, SyncOpts};
use sqlkit::diff::TableDef;
use sqlkit::dml::Lit;

use super::*;
use crate::worker::{CMP_DST, CMP_SRC};

/// 每侧最多读取的行数。超过就拒绝：只比对一部分会把"没读到的行"当成"只在另一侧"，生成错误的 DELETE
const CMP_LIMIT: usize = 50_000;

#[derive(Default)]
struct Side {
    cols: Vec<core_db::Column>,
    rows: Vec<Vec<core_db::Value>>,
    done: bool,
    error: Option<String>,
    truncated: bool,
}

pub(super) struct CmpDone {
    diff: DataDiff,
    dropped: Vec<String>,
}

enum Phase {
    Idle,
    Busy,
    Failed(String),
    Done(Box<CmpDone>),
}

pub(super) struct DataCmpState {
    src_conn: String,
    src_schema: String,
    table: String,
    dst_conn: Option<String>,
    dst_table: Entity<InputState>,
    dst_ident: String,
    key: Vec<String>,
    src: Side,
    dst: Side,
    phase: Phase,
    opts: SyncOpts,
}

fn show(l: &Lit) -> String {
    let s = match l {
        Lit::Null => "NULL".into(),
        Lit::Bool(b) => b.to_string(),
        Lit::Int(i) => i.to_string(),
        Lit::Float(f) => f.to_string(),
        Lit::Num(n) => n.clone(),
        Lit::Text(t) => t.clone(),
    };
    if s.chars().count() > 36 { format!("{}…", s.chars().take(36).collect::<String>()) } else { s.replace('\n', "⏎") }
}

fn key_text(d: &DataDiff, row: &[Lit]) -> String {
    d.key_ix.iter().map(|&p| format!("{}={}", d.columns[p], show(&row[p]))).collect::<Vec<_>>().join(", ")
}

impl Shell {
    pub(super) fn open_datacmp(&mut self, conn: &str, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        let dst_conn = self.connections.iter().find(|c| c.id != conn && self.sessions.get(&c.id).is_some_and(|s| s.state == ConnState::Ready)).map(|c| c.id.clone()).or_else(|| Some(conn.to_string()));
        let name = table.to_string();
        let dst_table = cx.new(|cx| InputState::new(window, cx).default_value(name));
        self.modal = Modal::DataCmp(Box::new(DataCmpState { src_conn: conn.into(), src_schema: schema.into(), table: table.into(), dst_conn, dst_table, dst_ident: String::new(), key: vec![], src: Side::default(), dst: Side::default(), phase: Phase::Idle, opts: SyncOpts::default() }));
        cx.notify();
    }

    #[cfg(feature = "snapshot")]
    pub(super) fn cmp_set_target(&mut self, conn: &str) {
        if let Modal::DataCmp(d) = &mut self.modal {
            d.dst_conn = Some(conn.to_string());
        }
    }

    fn cmp_fail(&mut self, msg: String, cx: &mut Context<Self>) {
        if let Modal::DataCmp(d) = &mut self.modal {
            d.phase = Phase::Failed(msg);
        }
        cx.notify();
    }

    /// `key` 是 i18n 键
    fn cmp_fail_key(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let msg = if key == "datacmp.err_too_big" { trf(self.lang, key, &[&CMP_LIMIT.to_string()]) } else { self.t(key).to_string() };
        self.cmp_fail(msg, cx);
    }

    pub(super) fn run_datacmp(&mut self, cx: &mut Context<Self>) {
        let Modal::DataCmp(d) = &mut self.modal else { return };
        if d.dst_conn.is_none() {
            return self.cmp_fail_key("datacmp.need_target", cx);
        }
        if d.dst_table.read(cx).value().trim().is_empty() {
            return self.cmp_fail_key("datacmp.err_no_table", cx);
        }
        d.phase = Phase::Busy;
        d.src = Side::default();
        d.dst = Side::default();
        let (conn, schema, table) = (d.src_conn.clone(), d.src_schema.clone(), d.table.clone());
        self.request_defs(&conn, schema, DefsPurpose::DataCmp { conn: conn.clone(), table });
        cx.notify();
    }

    /// 源表的结构到达：取主键，向两侧各发一条 `SELECT *`
    pub(super) fn datacmp_on_defs(&mut self, conn: String, table: String, defs: Vec<TableDef>, cx: &mut Context<Self>) {
        let Some(t) = defs.iter().find(|t| t.name == table) else { return self.cmp_fail_key("datacmp.err_no_key", cx) };
        let key: Vec<String> = t.columns.iter().filter(|c| c.pk).map(|c| c.name.clone()).collect();
        if key.is_empty() {
            return self.cmp_fail_key("datacmp.err_no_key", cx);
        }
        let (dst_conn, dst_name, src_schema) = {
            let Modal::DataCmp(d) = &self.modal else { return };
            (d.dst_conn.clone().unwrap_or_else(|| conn.clone()), d.dst_table.read(cx).value().trim().to_string(), d.src_schema.clone())
        };
        let dst_schema = if dst_conn == conn { src_schema.clone() } else { self.connections.iter().find(|c| c.id == dst_conn).map(Self::default_schema).unwrap_or_default() };
        let src_ident = sqlkit::dml::qualified(self.dialect_of(&conn), Some(&src_schema), &table);
        let dst_ident = sqlkit::dml::qualified(self.dialect_of(&dst_conn), Some(&dst_schema), &dst_name);
        if let Modal::DataCmp(d) = &mut self.modal {
            d.dst_ident = dst_ident.clone();
            d.key = key;
        }
        let (Some(a), Some(b)) = (self.sessions.get(&conn), self.sessions.get(&dst_conn)) else { return self.cmp_fail_key("datacmp.need_target", cx) };
        let _ = a.worker.tx.send(Cmd::Execute { tab: CMP_SRC, sql: format!("SELECT * FROM {src_ident}"), limit: CMP_LIMIT, cancel: QueryCancel::default() });
        let _ = b.worker.tx.send(Cmd::Execute { tab: CMP_DST, sql: format!("SELECT * FROM {dst_ident}"), limit: CMP_LIMIT, cancel: QueryCancel::default() });
        cx.notify();
    }

    pub(super) fn datacmp_columns(&mut self, tab: u64, columns: Vec<core_db::Column>) {
        if let Modal::DataCmp(d) = &mut self.modal {
            let side = if tab == CMP_SRC { &mut d.src } else { &mut d.dst };
            side.cols = columns;
        }
    }

    pub(super) fn datacmp_rows(&mut self, tab: u64, rows: Vec<Vec<core_db::Value>>) {
        if let Modal::DataCmp(d) = &mut self.modal {
            let side = if tab == CMP_SRC { &mut d.src } else { &mut d.dst };
            side.rows.extend(rows);
        }
    }

    pub(super) fn datacmp_done(&mut self, tab: u64, result: Result<ExecSummary, String>, truncated: bool, cx: &mut Context<Self>) {
        let Modal::DataCmp(d) = &mut self.modal else { return };
        let side = if tab == CMP_SRC { &mut d.src } else { &mut d.dst };
        side.done = true;
        side.truncated = truncated;
        side.error = result.err();
        if !(d.src.done && d.dst.done) {
            return;
        }
        if let Some(e) = d.src.error.clone().or_else(|| d.dst.error.clone()) {
            return self.cmp_fail(e, cx);
        }
        if d.src.truncated || d.dst.truncated {
            return self.cmp_fail_key("datacmp.err_too_big", cx);
        }
        let (s, mut dropped) = core_db::datacmp::to_table(&d.src.cols, &d.src.rows);
        let (t, dropped_dst) = core_db::datacmp::to_table(&d.dst.cols, &d.dst.rows);
        dropped.extend(dropped_dst);
        let key = d.key.clone();
        match datadiff::compare(&s, &t, &key) {
            Ok(diff) => {
                d.src = Side::default(); // 行数据不再需要，释放内存
                d.dst = Side::default();
                d.phase = Phase::Done(Box::new(CmpDone { diff, dropped }));
                cx.notify();
            }
            Err(k) => self.cmp_fail_key(k, cx),
        }
    }

    pub(super) fn render_datacmp(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::DataCmp(d) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let ready: Vec<(String, String, u32)> = self.connections.iter().filter(|c| self.sessions.get(&c.id).is_some_and(|s| s.state == ConnState::Ready)).map(|c| (c.id.clone(), c.name.clone(), c.color)).collect();
        let src_name = self.connections.iter().find(|c| c.id == d.src_conn).map(|c| c.name.clone()).unwrap_or_default();
        let busy = matches!(d.phase, Phase::Busy);
        let cur = d.dst_conn.clone();
        let opts = d.opts;
        let chips = h_flex().gap_1().flex_wrap().children(ready.iter().enumerate().map(|(i, (id, name, color))| {
            let on = cur.as_deref() == Some(id.as_str());
            let id2 = id.clone();
            h_flex()
                .id(SharedString::from(format!("cmp-chip-{i}")))
                .h(px(26.))
                .px_2()
                .gap_1p5()
                .items_center()
                .rounded_full()
                .cursor_pointer()
                .text_xs()
                .border_1()
                .border_color(if on { Hsla::from(rgb(*color)) } else { theme.border })
                .when(on, |d| d.bg(Hsla::from(rgb(*color)).opacity(0.12)))
                .child(div().size(px(6.)).rounded_full().bg(Hsla::from(rgb(*color))))
                .child(name.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Modal::DataCmp(d) = &mut this.modal {
                        d.dst_conn = Some(id2.clone());
                        d.phase = Phase::Idle;
                    }
                    cx.notify();
                }))
        }));
        let stat = |label: String, n: usize, color: Hsla| v_flex().flex_1().gap_0p5().p_3().rounded(px(6.)).border_1().border_color(theme.border).child(div().text_xl().font_family(crate::theme::MONO).font_weight(FontWeight::SEMIBOLD).text_color(color).child(i18n::fmt_count(self.lang, n as u64))).child(div().text_xs().text_color(theme.muted_foreground).child(label));
        let mut gen_out: Option<(Vec<String>, String)> = None;
        let result_el = match &d.phase {
            Phase::Idle => div().into_any_element(),
            Phase::Busy => div().text_sm().text_color(theme.muted_foreground).child(self.t("datacmp.busy")).into_any_element(),
            Phase::Failed(m) => div().text_sm().text_color(theme.danger).child(self.loc(m)).into_any_element(),
            Phase::Done(r) => {
                let df = &r.diff;
                if df.is_identical() {
                    div().text_sm().text_color(theme.success).child(trf(self.lang, "datacmp.same", &[&df.same.to_string()])).into_any_element()
                } else {
                    let dst_ident = d.dst_ident.clone();
                    let dialect = d.dst_conn.as_deref().map(|c| self.dialect_of(c)).unwrap_or(sqlkit::Dialect::Postgres);
                    gen_out = Some((datadiff::sync_sql(dialect, &dst_ident, df, opts), format!("Sync {}", d.table)));
                    let mut lines: Vec<(Hsla, String)> = vec![];
                    lines.extend(df.only_src.iter().take(3).map(|r| (theme.success, format!("+ {}", key_text(df, r)))));
                    lines.extend(df.only_dst.iter().take(3).map(|r| (theme.danger, format!("− {}", key_text(df, r)))));
                    lines.extend(df.changed.iter().take(4).map(|c| {
                        let cols = c.cols.iter().take(3).map(|&i| format!("{}: {} → {}", df.columns[i], show(&c.dst[i]), show(&c.src[i]))).collect::<Vec<_>>().join(" · ");
                        (theme.warning, format!("~ {} · {}", key_text(df, &c.src), cols))
                    }));
                    let tog = |id: &'static str, label: String, on: bool, cx: &mut Context<Self>, set: fn(&mut SyncOpts)| {
                        let b = Button::new(id).small().label(label);
                        let b = if on { b.primary() } else { b.outline() };
                        b.on_click(cx.listener(move |this, _, _, cx| {
                            if let Modal::DataCmp(d) = &mut this.modal {
                                set(&mut d.opts);
                            }
                            cx.notify();
                        }))
                    };
                    v_flex()
                        .gap_3()
                        .child(h_flex().gap_2().child(stat(self.t("datacmp.n_same").into(), df.same, theme.muted_foreground)).child(stat(self.t("datacmp.n_only_src").into(), df.only_src.len(), theme.success)).child(stat(self.t("datacmp.n_only_dst").into(), df.only_dst.len(), theme.danger)).child(stat(self.t("datacmp.n_changed").into(), df.changed.len(), theme.warning)))
                        .when(!df.skipped.is_empty() || !r.dropped.is_empty(), |v| {
                            let mut all = df.skipped.clone();
                            all.extend(r.dropped.iter().cloned());
                            v.child(div().text_xs().text_color(theme.muted_foreground).child(trf(self.lang, "datacmp.skipped", &[&all.join(", ")])))
                        })
                        .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("datacmp.preview")))
                        .child(v_flex().gap_1().p_3().rounded(px(5.)).bg(theme.background).border_1().border_color(theme.border).font_family(crate::theme::MONO).text_xs().children(lines.into_iter().map(|(c, t)| div().text_color(c).truncate().child(t))))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(tog("cmp-ins", format!("{} {}", self.t("datacmp.insert"), df.only_src.len()), opts.insert, cx, |o| o.insert = !o.insert))
                                .child(tog("cmp-upd", format!("{} {}", self.t("datacmp.update"), df.changed.len()), opts.update, cx, |o| o.update = !o.update))
                                .child(tog("cmp-del", format!("{} {}", self.t("datacmp.delete"), df.only_dst.len()), opts.delete, cx, |o| o.delete = !o.delete)),
                        )
                        .into_any_element()
                }
            }
        };
        let dst_conn = d.dst_conn.clone();
        let dst_input = d.dst_table.clone();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(format!("{} · {}", self.t("datacmp.title"), d.table)))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("datacmp.hint")))
            .child(v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("diff.source"))).child(div().text_sm().child(format!("{src_name} · {}", d.table))))
            .child(v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("diff.target"))).child(chips))
            .child(v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("datacmp.target_table"))).child(Input::new(&dst_input)))
            .child(result_el);
        let can_gen = gen_out.as_ref().is_some_and(|(v, _)| !v.is_empty());
        let footer = h_flex()
            .gap_2()
            .justify_end()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(Button::new("cmp-close").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            })))
            .child(Button::new("cmp-run").outline().small().icon(IconName::GitCompareArrows).label(self.t("datacmp.run")).disabled(busy || dst_conn.is_none()).on_click(cx.listener(|this, _, _, cx| this.run_datacmp(cx))))
            .when(gen_out.is_some(), |f| {
                let (stmts, title) = gen_out.clone().unwrap();
                f.child(Button::new("cmp-gen").primary().small().icon(IconName::FileCode).label(self.t("datacmp.gen")).disabled(!can_gen).on_click(cx.listener(move |this, _, _, cx| {
                    if stmts.is_empty() {
                        this.toast = Some(this.t("datacmp.no_stmts").to_string());
                        this.toast_ok = false;
                    } else {
                        this.pending_tabs.push((dst_conn.clone(), stmts.join("\n"), title.clone(), false));
                        this.modal = Modal::None;
                    }
                    cx.notify();
                })))
            });
        Some(self.overlay_with_footer(window, cx, 720., body, footer).into_any_element())
    }
}
