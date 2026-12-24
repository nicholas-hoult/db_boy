//! 表设计器、数据生成、数据概要、数据字典、进程列表的界面接线（纯逻辑在 sqlkit::{designer,datagen,inspect}，已单测）。
//! 这些功能都只「生成语句并放进新标签页」，由用户按 ⌘↵ 执行——走原有的访问模式拦截与破坏性确认，不绕过。

use sqlkit::designer::{self, EditedColumn, EditedIndex};
use sqlkit::diff::{ColumnDef, ForeignKey, IndexDef, TableDef};

use super::*;

pub(super) struct DesignRow {
    orig: Option<String>,
    pub(super) name: Entity<InputState>,
    ty: Entity<InputState>,
    default: Entity<InputState>,
    nullable: bool,
    pk: bool,
}

/// 设计器里的一行索引。列写成逗号分隔的一个输入框（够用、也最省地方）。
pub(super) struct IdxRow {
    orig: Option<String>,
    name: Entity<InputState>,
    cols: Entity<InputState>,
    unique: bool,
}

pub(super) struct DesignState {
    conn: String,
    table: String,
    original: Vec<ColumnDef>,
    original_idx: Vec<IndexDef>,
    original_fks: Vec<ForeignKey>,
    original_ddl: Option<String>,
    pub(super) rows: Vec<DesignRow>,
    idx_rows: Vec<IdxRow>,
}

impl Shell {
    pub(super) fn tools_on_defs(&mut self, purpose: DefsPurpose, defs: Vec<TableDef>, cx: &mut Context<Self>) {
        match purpose {
            DefsPurpose::Profile { conn, table } => {
                let d = self.dialect_of(&conn);
                if let Some(t) = defs.iter().find(|t| t.name == table) {
                    let cols: Vec<(String, String)> = t.columns.iter().map(|c| (c.name.clone(), c.type_name.clone())).collect();
                    if let Some(sql) = sqlkit::inspect::profile_sql(d, &table, &cols) {
                        let title = trf(self.lang, "tab.profile", &[&table]);
                        self.pending_tabs.push((Some(conn), sql, title, true));
                    }
                }
            }
            DefsPurpose::Datagen { conn, table } => {
                let d = self.dialect_of(&conn);
                if let Some(t) = defs.iter().find(|t| t.name == table) {
                    let cols: Vec<sqlkit::datagen::GenColumn> = t.columns.iter().map(|c| sqlkit::datagen::GenColumn { name: c.name.clone(), type_name: c.type_name.clone(), nullable: c.nullable, pk: c.pk }).collect();
                    let now = now_ms() as u64;
                    let stmts = sqlkit::datagen::generate(d, &table, &cols, DATAGEN_ROWS, now, (now / 1000) % 1_000_000, 100);
                    if stmts.is_empty() {
                        self.toast = Some(self.t("designer.err_no_columns").to_string());
                        self.toast_ok = false;
                    } else {
                        let title = trf(self.lang, "tab.datagen", &[&table]);
                        self.pending_tabs.push((Some(conn), stmts.join("\n\n"), title, false));
                        self.toast = Some(trf(self.lang, "datagen.done", &[&DATAGEN_ROWS.to_string()]));
                        self.toast_ok = true;
                    }
                }
            }
            DefsPurpose::Dictionary { conn } => {
                let name = self.connections.iter().find(|c| c.id == conn).map(|c| c.name.clone()).unwrap_or_default();
                let lang = self.lang;
                let md = sqlkit::inspect::dictionary_markdown_with(&name, &defs, &|k| sqlkit::inspect::DICT_KEYS.iter().find(|x| **x == k).map(|x| tr(lang, *x).to_string()).unwrap_or_default());
                let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("Downloads");
                let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
                let path = dir.join(format!("db_boy-dictionary-{safe}-{}.md", now_ms() / 1000));
                match std::fs::write(&path, md) {
                    Ok(()) => {
                        self.toast = Some(trf(self.lang, "dict.done", &[&path.display().to_string()]));
                        self.toast_ok = true;
                    }
                    Err(e) => {
                        self.toast = Some(e.to_string());
                        self.toast_ok = false;
                    }
                }
            }
            DefsPurpose::Design { conn, table } => {
                if let Some(t) = defs.into_iter().find(|t| t.name == table) {
                    self.pending_design = Some((conn, table, t));
                }
            }
            _ => {}
        }
        cx.notify();
    }

    /// 有一份待打开的设计器数据时，建好输入框并打开弹窗（需要 window，所以放在 render 里调用）。
    pub(super) fn take_pending_design(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((conn, table, def)) = self.pending_design.take() else { return };
        let (cols, idxs, fks, ddl) = (def.columns, def.indexes, def.foreign_keys, def.native_ddl);
        let rows = cols.iter().map(|c| Self::design_row(Some(c.name.clone()), c, window, cx)).collect();
        let idx_rows = idxs.iter().map(|i| Self::idx_row(Some(i.name.clone()), i, window, cx)).collect();
        self.modal = Modal::Design(Box::new(DesignState { conn, table, original: cols, original_idx: idxs, original_fks: fks, original_ddl: ddl, rows, idx_rows }));
    }

    fn idx_row(orig: Option<String>, i: &IndexDef, window: &mut Window, cx: &mut Context<Self>) -> IdxRow {
        let mk = |window: &mut Window, cx: &mut Context<Self>, v: String| {
            let input = cx.new(|cx| InputState::new(window, cx).default_value(v));
            cx.observe(&input, |_, _, cx| cx.notify()).detach();
            input
        };
        IdxRow { orig, name: mk(window, cx, i.name.clone()), cols: mk(window, cx, i.columns.join(", ")), unique: i.unique }
    }

    fn design_row(orig: Option<String>, c: &ColumnDef, window: &mut Window, cx: &mut Context<Self>) -> DesignRow {
        let mk = |window: &mut Window, cx: &mut Context<Self>, v: String| {
            let input = cx.new(|cx| InputState::new(window, cx).default_value(v));
            cx.observe(&input, |_, _, cx| cx.notify()).detach();
            input
        };
        DesignRow { orig, name: mk(window, cx, c.name.clone()), ty: mk(window, cx, c.type_name.clone()), default: mk(window, cx, c.default.clone().unwrap_or_default()), nullable: c.nullable, pk: c.pk }
    }

    fn design_plan(&self, ds: &DesignState, cx: &App) -> Result<Vec<String>, &'static str> {
        let edited: Vec<EditedColumn> = ds
            .rows
            .iter()
            .map(|r| {
                let default = r.default.read(cx).value().trim().to_string();
                // 界面不编辑 extra（MySQL 的自增 / 注释等）：沿用原列的，MODIFY COLUMN 时才不会被删掉；新增列没有
                let extra = r.orig.as_deref().and_then(|o| ds.original.iter().find(|c| c.name == o)).and_then(|c| c.extra.clone());
                EditedColumn { orig: r.orig.clone(), def: ColumnDef { name: r.name.read(cx).value().trim().to_string(), type_name: r.ty.read(cx).value().trim().to_string(), nullable: r.nullable, default: if default.is_empty() { None } else { Some(default) }, pk: r.pk, extra } }
            })
            .collect();
        let edited_idx: Vec<EditedIndex> = ds
            .idx_rows
            .iter()
            .map(|r| {
                let columns = r.cols.read(cx).value().split(',').map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
                EditedIndex { orig: r.orig.clone(), def: IndexDef { name: r.name.read(cx).value().trim().to_string(), columns, unique: r.unique } }
            })
            .collect();
        designer::plan_all(self.dialect_of(&ds.conn), &ds.table, &ds.original, &edited, &ds.original_idx, &edited_idx, &ds.original_fks, ds.original_ddl.as_deref())
    }

    pub(super) fn render_design(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Design(ds) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let plan = self.design_plan(ds, cx);
        let title = format!("{} · {}", self.t("designer.title"), ds.table);
        let rows: Vec<(Entity<InputState>, Entity<InputState>, Entity<InputState>, bool, bool)> = ds.rows.iter().map(|r| (r.name.clone(), r.ty.clone(), r.default.clone(), r.nullable, r.pk)).collect();
        let idx_rows: Vec<(Entity<InputState>, Entity<InputState>, bool)> = ds.idx_rows.iter().map(|r| (r.name.clone(), r.cols.clone(), r.unique)).collect();
        let head = |s: SharedString| div().text_xs().text_color(theme.muted_foreground).child(s);
        let toggle = |id: &'static str, i: usize, label: SharedString, on: bool, cx: &mut Context<Self>, set: fn(&mut DesignRow)| {
            let b = Button::new((id, i)).small().w(px(56.)).label(label);
            let b = if on { b.primary() } else { b.outline() };
            b.on_click(cx.listener(move |this, _, _, cx| {
                if let Modal::Design(ds) = &mut this.modal {
                    if let Some(r) = ds.rows.get_mut(i) {
                        set(r);
                    }
                }
                cx.notify();
            }))
        };
        let (l_null, l_pk) = (SharedString::from(self.t("designer.nullable")), SharedString::from(self.t("designer.pk")));
        let row_els: Vec<AnyElement> = rows
            .into_iter()
            .enumerate()
            .map(|(i, (name, ty, def, nullable, pk))| {
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(Input::new(&name)))
                    .child(div().w(px(150.)).child(Input::new(&ty)))
                    .child(div().w(px(110.)).child(Input::new(&def)))
                    .child(toggle("dn", i, l_null.clone(), nullable, cx, |r| r.nullable = !r.nullable))
                    .child(toggle("dp", i, l_pk.clone(), pk, cx, |r| r.pk = !r.pk))
                    .child(Button::new(("dd", i)).ghost().small().icon(IconName::Trash).on_click(cx.listener(move |this, _, _, cx| {
                        if let Modal::Design(ds) = &mut this.modal {
                            if i < ds.rows.len() {
                                ds.rows.remove(i);
                            }
                        }
                        cx.notify();
                    })))
                    .into_any_element()
            })
            .collect();
        let l_unique = SharedString::from(self.t("designer.idx_unique"));
        let idx_els: Vec<AnyElement> = idx_rows
            .into_iter()
            .enumerate()
            .map(|(i, (name, cols, unique))| {
                let b = Button::new(("iu", i)).small().w(px(72.)).label(l_unique.clone());
                let b = if unique { b.primary() } else { b.outline() };
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().w(px(220.)).child(Input::new(&name)))
                    .child(div().flex_1().min_w_0().child(Input::new(&cols)))
                    .child(b.on_click(cx.listener(move |this, _, _, cx| {
                        if let Modal::Design(ds) = &mut this.modal {
                            if let Some(r) = ds.idx_rows.get_mut(i) {
                                r.unique = !r.unique;
                            }
                        }
                        cx.notify();
                    })))
                    .child(Button::new(("id", i)).ghost().small().icon(IconName::Trash).on_click(cx.listener(move |this, _, _, cx| {
                        if let Modal::Design(ds) = &mut this.modal {
                            if i < ds.idx_rows.len() {
                                ds.idx_rows.remove(i);
                            }
                        }
                        cx.notify();
                    })))
                    .into_any_element()
            })
            .collect();
        let preview = match &plan {
            Ok(v) if v.is_empty() => div().text_sm().text_color(theme.muted_foreground).child(self.t("designer.no_changes")).into_any_element(),
            Ok(v) => div().id("design-sql").max_h(px(200.)).overflow_y_scroll().p_3().rounded(px(5.)).bg(theme.background).border_1().border_color(theme.border).font_family(crate::theme::MONO).text_xs().child(v.join("\n")).into_any_element(),
            Err(k) => div().text_sm().text_color(theme.danger).child(self.t(k)).into_any_element(),
        };
        let sql = plan.as_ref().ok().filter(|v| !v.is_empty()).map(|v| v.join("\n"));
        let conn = ds.conn.clone();
        let table = ds.table.clone();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("designer.hint")))
            .child(h_flex().gap_2().child(div().flex_1().child(head(self.t("designer.col_name").into()))).child(div().w(px(150.)).child(head(self.t("designer.col_type").into()))).child(div().w(px(110.)).child(head(self.t("designer.col_default").into()))).child(div().w(px(156.))))
            .children(row_els)
            .child(
                h_flex().child(Button::new("design-add").outline().small().icon(IconName::Plus).label(self.t("designer.add_col")).on_click(cx.listener(move |this, _, window, cx| {
                    let blank = ColumnDef { name: String::new(), type_name: String::new(), nullable: true, default: None, pk: false, extra: None };
                    let row = Self::design_row(None, &blank, window, cx);
                    if let Modal::Design(ds) = &mut this.modal {
                        ds.rows.push(row);
                    }
                    cx.notify();
                }))),
            )
            .child(div().mt_2().text_sm().font_weight(FontWeight::SEMIBOLD).child(self.t("designer.indexes")))
            .child(h_flex().gap_2().child(div().w(px(220.)).child(head(self.t("designer.idx_name").into()))).child(div().flex_1().child(head(self.t("designer.idx_cols").into()))).child(div().w(px(112.))))
            .children(idx_els)
            .child(
                h_flex().child(Button::new("design-add-idx").outline().small().icon(IconName::Plus).label(self.t("designer.add_idx")).on_click(cx.listener(move |this, _, window, cx| {
                    let blank = IndexDef { name: String::new(), columns: vec![], unique: false };
                    let row = Self::idx_row(None, &blank, window, cx);
                    if let Modal::Design(ds) = &mut this.modal {
                        ds.idx_rows.push(row);
                    }
                    cx.notify();
                }))),
            )
            .child(preview);
        let footer = h_flex()
            .gap_2()
            .justify_end()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(Button::new("design-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            })))
            .child(Button::new("design-open").primary().small().icon(IconName::FileCode).label(self.t("designer.open_sql")).disabled(sql.is_none()).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(s) = &sql {
                    let title = trf(this.lang, "tab.design", &[&table]);
                    this.pending_tabs.push((Some(conn.clone()), s.clone(), title, false));
                    this.modal = Modal::None;
                    cx.notify();
                }
            })));
        Some(self.overlay_with_footer(window, cx, 780., body, footer).into_any_element())
    }

    pub(super) fn open_process_list(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = self.tab_conn(self.active) else {
            self.toast = Some(self.t("import.pick_conn").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        };
        let dialect = match self.connections.iter().find(|c| c.id == conn).map(|c| c.engine) {
            Some(Engine::Postgres) => Some(sqlkit::Dialect::Postgres),
            Some(Engine::Mysql) => Some(sqlkit::Dialect::Mysql),
            _ => None,
        };
        match dialect.and_then(sqlkit::inspect::process_list_sql) {
            Some(sql) => {
                let title = self.t("proc.title").to_string();
                self.pending_tabs.push((Some(conn), sql.to_string(), title, true));
            }
            None => {
                self.toast = Some(self.t("proc.unsupported").to_string());
                self.toast_ok = false;
            }
        }
        cx.notify();
    }

    pub(super) fn open_dictionary(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = self.tab_conn(self.active) else {
            self.toast = Some(self.t("import.pick_conn").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        };
        let Some(cfg) = self.connections.iter().find(|c| c.id == conn) else { return };
        let schema = Self::default_schema(cfg);
        self.request_defs(&conn, schema, DefsPurpose::Dictionary { conn: conn.clone() });
        self.toast = Some(self.t("defs.loading").to_string());
        self.toast_ok = true;
        cx.notify();
    }
}

const DATAGEN_ROWS: usize = 100;
