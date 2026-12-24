//! 主视图：左侧连接/Schema 树 · 中间标签页（编辑器 + 网格）· 底部状态栏 · 各类弹层。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use core_db::{AccessMode, ConnectionConfig, Engine, ExecSummary, SchemaKind, SchemaNode};
use core_db::query_cancel::QueryCancel;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    input::{EditorState, Input, InputEvent, InputState, Editor},
    table::{DataTable, TableEvent, TableState},
    *,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_kit::{prelude::FluentBuilder, *};
use i18n::{Lang, tr, trf};
use core_db::export::Format;
use sqlkit::classify::{Kind, classify};
use store::{HistoryItem, Keychain, Store};

use crate::grid::GridDelegate;
use crate::worker::{self, is_cmp, Cmd, DumpTarget, Event, Worker, TRANSFER_BATCH, TRANSFER_DONE};

mod bytes;
mod colmgr;
mod datacmp;
mod explain;
mod find;
mod params;
mod proc;
mod tools;
mod valuefilter;
mod diag;
mod history;
mod bulkedit;
#[cfg(feature = "snapshot")]
mod snapshot;
#[cfg(feature = "snapshot")]
pub use snapshot::run as snapshot_run;
#[cfg(all(test, feature = "snapshot"))]
mod query_state_tests;
#[cfg(all(test, feature = "snapshot"))]
mod sidebar_tests;
#[cfg(all(test, feature = "snapshot"))]
mod history_tests;

actions!(db_boy, [RunQuery, RunAll, StopQuery, NewTab, CloseTab, OpenPalette, CloseModal, PaletteUp, PaletteDown, FindInResults]);

pub fn keymap_path() -> std::path::PathBuf {
    store::data_dir().join("keymap.json")
}

/// 读 keymap.json 绑定快捷键；文件有错就回退默认并返回错误文字（由界面提示）。
pub fn bind_keys(cx: &mut gpui_kit::App) -> Option<String> {
    let (map, err) = match std::fs::read_to_string(keymap_path()).map_err(|e| e.to_string()).or_else(|e| if e.contains("No such file") { Ok(String::new()) } else { Err(e) }).and_then(|t| store::keymap::resolve(&t)) {
        Ok(m) => (m, None),
        Err(e) => (store::keymap::resolve("").unwrap_or_default(), Some(e)),
    };
    let mut binds = vec![];
    for (action, key) in &map {
        // KeyBinding 需要 'static 的键位串；只在启动时绑定一次，几个字符串，泄漏无妨
        let k: &'static str = Box::leak(key.clone().into_boxed_str());
        match action.as_str() {
            "RunQuery" => binds.push(KeyBinding::new(k, RunQuery, None)),
            "RunAll" => binds.push(KeyBinding::new(k, RunAll, None)),
            "StopQuery" => binds.push(KeyBinding::new(k, StopQuery, None)),
            "NewTab" => binds.push(KeyBinding::new(k, NewTab, None)),
            "CloseTab" => binds.push(KeyBinding::new(k, CloseTab, None)),
            "OpenPalette" => binds.push(KeyBinding::new(k, OpenPalette, None)),
            "CloseModal" => binds.push(KeyBinding::new(k, CloseModal, None)),
            "FindInResults" => binds.push(KeyBinding::new(k, FindInResults, None)),
            _ => {}
        }
    }
    // 命令面板内的上下选择（固定，不走 keymap.json；只在面板的 key context 里生效，不影响编辑器光标）
    binds.push(KeyBinding::new("up", PaletteUp, Some("DbBoyPalette")));
    binds.push(KeyBinding::new("down", PaletteDown, Some("DbBoyPalette")));
    cx.bind_keys(binds);
    err
}

const ROW_LIMIT: usize = 1_000_000;
const COLORS: [u32; 6] = [0x4C8DFF, 0x34C38F, 0xF5A524, 0xF0616D, 0xB07CFF, 0x8A94A6];

#[derive(Clone, PartialEq)]
enum ConnState {
    Connecting,
    Ready,
    Failed(String),
}

struct Session {
    worker: Worker,
    state: ConnState,
}

struct Tab {
    id: u64,
    title: String,
    conn: Option<String>,
    editor: Entity<EditorState>,
    table: Entity<TableState<GridDelegate>>,
    running: bool,
    cancel: Option<QueryCancel>,
    cancel_pending: bool,
    cancel_error: Option<String>,
    /// 这次执行开始的时间：状态栏显示「已运行多久」
    started: Option<std::time::Instant>,
    queue: VecDeque<String>,
    summary: Option<(u64, u64, bool)>, // 行数, 毫秒, 是否截断
    affected: Option<u64>,
    error: Option<String>,
    cancelled: bool,
    /// 最近一次"用户亲手执行"的单条 SELECT，排序/过滤都基于它重写（不改编辑器里的文字）
    base_sql: Option<String>,
    order: Vec<(String, bool)>,
    filter: Entity<InputState>,
    selected: Option<usize>,
    /// SQL 诊断计数：(错误, 警告, 提示)
    lint: diag::Counts,
    /// 当前结果真正套用的过滤条件（过滤框里的文字按回车才会应用）；批量更新要核对它和过滤框是否一致
    applied_filter: String,
    catalog: std::rc::Rc<std::cell::RefCell<crate::completion::Catalog>>,
    _subs: Vec<Subscription>,
}

/// 行详情里正在编辑的单元格
struct EditState {
    tab: usize,
    row: usize,
    col: usize,
    input: Entity<InputState>,
}

struct ConnForm {
    editing: Option<String>,
    engine: Engine,
    access: AccessMode,
    color: u32,
    url: Entity<InputState>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    group: Entity<InputState>,
    ssh_on: bool,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_key: Entity<InputState>,
    ssl_mode: &'static str,
    ssl_root_cert: Entity<InputState>,
    message: Option<(bool, String)>,
}

#[derive(Clone, Copy)]
enum FilePurpose {
    DuckFile,
    Dbx,
    OpenSql,
    ImportCsv,
    Dbeaver,
}

#[derive(Clone)]
enum DefsPurpose {
    Ddl { conn: String, table: String },
    Er { conn: String },
    DiffA,
    DiffB,
    Profile { conn: String, table: String },
    Datagen { conn: String, table: String },
    Dictionary { conn: String },
    Design { conn: String, table: String },
    DataCmp { conn: String, table: String },
}

struct DiffState {
    a: Option<String>,
    b: Option<String>,
    defs_a: Option<Vec<sqlkit::diff::TableDef>>,
    defs_b: Option<Vec<sqlkit::diff::TableDef>>,
    sql: Option<String>,
    busy: bool,
    /// 可以直接执行的语句，和无法自动执行、要人工处理的说明（见 sqlkit::diff::sync_statements）
    stmts: Vec<sqlkit::diff::SyncStmt>,
    manual: Vec<String>,
    /// 正在二次确认「对目标执行」
    confirm: bool,
    running: bool,
    error: Option<String>,
}

struct ErState {
    conn_name: String,
    defs: Vec<sqlkit::diff::TableDef>,
}

struct CsvImport {
    conn: String,
    table: Entity<InputState>,
    parsed: sqlkit::csvimport::CsvTable,
    types: Vec<sqlkit::csvimport::Inferred>,
    create: bool,
    /// 来自电子表格时：文件、所有工作表名、当前选中的是第几个、公式错误值（按空值导入）的单元格数
    excel: Option<ExcelSrc>,
}

struct ExcelSrc {
    path: std::path::PathBuf,
    sheets: Vec<String>,
    cur: usize,
    error_cells: usize,
}

struct AiState {
    conn: Option<String>,
    prompt: Entity<InputState>,
    endpoint: Entity<InputState>,
    model: Entity<InputState>,
    key: Entity<InputState>,
    show_cfg: bool,
    busy: bool,
    error: Option<String>,
}

enum Modal {
    None,
    Ai(Box<AiState>),
    Transfer { to: Option<String> },
    Er(Box<ErState>),
    Diff(Box<DiffState>),
    Design(Box<tools::DesignState>),
    DataCmp(Box<datacmp::DataCmpState>),
    Columns { tab: u64 },
    ImportCsv(Box<CsvImport>),
    Conn(Box<ConnForm>),
    Palette(Entity<InputState>),
    History(Box<history::HistState>),
    Settings,
    Confirm { tab: usize, sql: String, all: bool },
    /// 行内编辑生成的 UPDATE，确认后才执行
    EditPreview { tab: usize, sql: String },
    /// 执行前填 SQL 参数（`:name`）
    Params(Box<params::ParamsState>),
    /// 终止进程列表里选中的会话
    Kill(Box<proc::KillState>),
    /// 执行计划树（Explain 可视化）
    Plan(Box<explain::PlanState>),
    /// 按列值筛选（勾选这一列里的值）
    ValueFilter(Box<valuefilter::VfState>),
    Lint(Box<diag::LintState>),
    Bulk(Box<bulkedit::BulkState>),
    /// 错误提示被截断时，点「详情」看完整内容并复制
    ErrorDetail(String),
}

/// 侧栏里一行（扁平化后）
#[derive(Clone)]
struct TreeRow {
    key: String,
    depth: usize,
    label: String,
    detail: String,
    icon: IconName,
    conn: String,
    path: Vec<String>,
    expandable: bool,
    expanded: bool,
    is_conn: bool,
    color: u32,
    state: Option<ConnState>,
    pk: bool,
    /// 分组标题行
    is_group: bool,
}

pub struct Shell {
    store: Store,
    lang: Lang,
    theme_id: String,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    connections: Vec<ConnectionConfig>,
    sessions: HashMap<String, Session>,
    expanded: HashSet<String>,
    collapsed_groups: HashSet<String>,
    children: HashMap<String, Vec<SchemaNode>>,
    /// 侧栏搜索时补取过表列表的 schema（key_of 键）：防止每敲一个字重复请求；展开时移除，见 prefetch_for_search
    prefetch_requested: HashSet<String>,
    tabs: Vec<Tab>,
    active: usize,
    next_tab: u64,
    modal: Modal,
    search: Entity<InputState>,
    toast: Option<String>,
    toast_ok: bool,
    last_sql: HashMap<u64, String>,
    search_cache: String,
    pending_filter_clear: Option<usize>,
    /// 结果内搜索：输入框按需创建，命中保存在各标签页的网格委托里
    find: Option<Entity<InputState>>,
    find_open: bool,
    find_case: bool,
    find_sub: Option<Subscription>,
    /// SQL 参数：上次填的原始文本（预填用）、已确认待代入的值
    param_memory: HashMap<String, String>,
    params_ready: Option<HashMap<String, sqlkit::dml::Lit>>,
    pending_params: Option<(Vec<String>, bool)>,
    /// 正在执行的「终止会话」：(来源标签页, PG 是否返回了 false)
    kill_state: Option<(usize, bool)>,
    refilter_after_clear: Option<usize>,
    /// 上一帧是否有弹窗：弹窗关闭的那一帧把焦点还给编辑器（弹窗里聚焦的输入框没了，焦点会丢，快捷键就不灵）
    modal_was_open: bool,
    update_origin: Option<usize>,
    defs_wait: HashMap<u64, DefsPurpose>,
    next_token: u64,
    pending_tabs: Vec<(Option<String>, String, String, bool)>,
    pending_design: Option<(String, String, sqlkit::diff::TableDef)>,
    explain_next: bool,
    /// 正在等计划结果的标签页；结果落地后弹出计划树
    explain_tab: Option<u64>,
    autorun: Option<String>,
    palette_sel: usize,
    palette_scroll: ScrollHandle,
    toast_seen: Option<(String, std::time::Instant)>,
    last_session: String,
    last_session_check: std::time::Instant,
    /// 有标签页在运行时，每秒刷新一次（状态栏的已运行时长）
    last_tick: std::time::Instant,
    lang_refresh: bool,
    transfer_stats: Option<drivers::dump::DumpStats>,
    picked: Option<(FilePurpose, std::path::PathBuf)>,
    import_rows: usize,
    import_conn: Option<String>,
    edit: Option<EditState>,
    detail_open: bool,
    focus: FocusHandle,
    _poll: Task<()>,
}

fn key_of(conn: &str, path: &[String]) -> String {
    let mut k = conn.to_string();
    for p in path {
        k.push('\u{1}');
        k.push_str(p);
    }
    k
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, keymap_error: Option<String>) -> Self {
        let dir = store::data_dir();
        let store = Store::open(dir.join("db_boy.db").to_str().unwrap_or(":memory:"), Box::new(Keychain)).unwrap_or_else(|_| Store::open(":memory:", Box::new(store::MemorySecrets::default())).unwrap());
        let lang = store
            .setting("lang")
            .and_then(|c| Lang::from_code(&c))
            .unwrap_or_else(|| Lang::detect(&std::env::var("LANG").unwrap_or_default()));
        // 兼容旧版：theme = dark | light；新版：theme_id = 预设 id
        let theme_id = store
            .setting("theme_id")
            .filter(|id| palette::by_id(id).is_some())
            .unwrap_or_else(|| if store.setting("theme").as_deref() == Some("light") { "db_boy-light".into() } else { "db_boy-dark".into() });
        let _ = &window;
        crate::theme::apply(cx, palette::by_id(&theme_id).unwrap_or(&palette::DARK));
        let connections = store.list_connections().unwrap_or_default();
        let (events_tx, events_rx) = channel();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(tr(lang, "sidebar.search")));
        cx.observe(&search, |this, s, cx| {
            this.search_cache = s.read(cx).value().to_string();
            this.prefetch_for_search();
            cx.notify();
        })
        .detach();
        // 每 16ms 排空一次事件，合并成一次重绘
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(16)).await;
                let alive = this.update(cx, |this, cx| this.drain(cx)).is_ok();
                if !alive {
                    break;
                }
            }
        });
        let mut app = Self {
            store,
            lang,
            theme_id,
            events_tx,
            events_rx,
            connections,
            sessions: HashMap::new(),
            expanded: HashSet::new(),
            collapsed_groups: HashSet::new(),
            children: HashMap::new(),
            prefetch_requested: HashSet::new(),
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
            detail_open: true,
            focus: cx.focus_handle(),
            _poll: poll,
        };
        if !app.restore_session(window, cx) {
            app.new_tab(None, "", window, cx);
        }
        cx.on_app_quit(|this: &mut Self, cx| {
            this.save_session(cx);
            async {}
        })
        .detach();
        if let Some(e) = keymap_error {
            app.toast = Some(trf(lang, "keymap.error", &[&app.loc(&e)]));
            app.toast_ok = false;
        }
        app
    }

    fn t(&self, key: &'static str) -> &'static str {
        tr(self.lang, key)
    }

    // ---------- 事件 ----------
    fn drain(&mut self, cx: &mut Context<Self>) {
        let mut dirty = false;
        // 提示自动消失：成功 6 秒，错误 15 秒（给用户时间读）
        match self.toast.clone() {
            Some(t) => {
                if self.toast_seen.as_ref().is_none_or(|(s, _)| *s != t) {
                    self.toast_seen = Some((t, std::time::Instant::now()));
                } else if let Some((_, at)) = &self.toast_seen {
                    if at.elapsed() > Duration::from_secs(if self.toast_ok { 6 } else { 15 }) {
                        self.toast = None;
                        self.toast_seen = None;
                        dirty = true;
                    }
                }
            }
            None => self.toast_seen = None,
        }
        if self.last_tick.elapsed() >= Duration::from_secs(1) && self.tabs.iter().any(|t| t.running) {
            self.last_tick = std::time::Instant::now();
            dirty = true;
        }
        if self.last_session_check.elapsed() > Duration::from_secs(10) {
            self.last_session_check = std::time::Instant::now();
            self.save_session(cx);
        }
        let mut pending_rows: HashMap<u64, Vec<Vec<core_db::Value>>> = HashMap::new();
        let mut events = vec![];
        while let Ok(e) = self.events_rx.try_recv() {
            events.push(e);
        }
        for e in events {
            dirty = true;
            match e {
                Event::Started { tab, cancel } => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.cancel.as_ref().is_some_and(|current| current.same_request(&cancel))) {
                        t.started = Some(std::time::Instant::now());
                    }
                }
                Event::CancelResult { tab, cancel, result } => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.cancel.as_ref().is_some_and(|current| current.same_request(&cancel))) {
                        if let Err(error) = result {
                            t.cancel_pending = false;
                            t.cancel_error = Some(error.clone());
                            self.toast = Some(trf(self.lang, "status.cancel_failed", &[&error]));
                            self.toast_ok = false;
                        }
                    }
                }
                Event::Connected { conn, cancel } => {
                    if let Some(s) = self.sessions.get_mut(&conn) {
                        s.state = ConnState::Ready;
                        s.worker.cancel = Some(cancel);
                        let _ = s.worker.tx.send(Cmd::Schema { path: vec![] });
                    }
                    // 重连：上次搜索补取失败的 schema 允许再取一次
                    let prefix = format!("{conn}\u{1}");
                    self.prefetch_requested.retain(|k| !k.starts_with(&prefix));
                    self.expanded.insert(conn.clone());
                    if self.autorun.as_deref() == Some(conn.as_str()) {
                        self.autorun = None;
                        self.run(false, true, cx);
                    }
                }
                Event::ConnectFailed { conn, error } => {
                    // 失败原因必须让用户看到：之前只在侧栏画一个红点，密码错了 / 主机连不上 / SSH 隧道起不来都不知道为什么
                    let name = self.connections.iter().find(|c| c.id == conn).map(|c| c.name.clone()).unwrap_or_else(|| conn.clone());
                    // 附上「下一步该做什么」：ssh 密钥带口令、域名解析失败、服务器没开 SSL 之类，原始报错是英文原文，用户常看不出该改哪里
                    let hint = sqlkit::hint::connect_hint(&sqlkit::errcode::plain(&error)).map(|k| tr(self.lang, k));
                    let base = trf(self.lang, "conn.failed", &[&name, &error]);
                    self.toast = Some(match hint {
                        Some(h) => format!("{base} · {h}"),
                        None => base,
                    });
                    self.toast_ok = false;
                    if let Some(s) = self.sessions.get_mut(&conn) {
                        s.state = ConnState::Failed(error);
                    }
                }
                Event::Schema { conn, path, result } => match result {
                    Ok(nodes) => {
                        // 表列表到达：表不多时顺手预取各表的列，供补全使用。
                        // 搜索补取来的（没展开）不预取列：否则一次搜索会把每个 schema 的每张表都排进工作线程，挡住用户的 SQL；
                        // 之后真展开时 toggle_node 会重取一次表列表，那时再预取列
                        if path.len() == 1 && nodes.len() <= 200 && !self.prefetch_requested.contains(&key_of(&conn, &path)) {
                            for n in nodes.iter().filter(|n| matches!(n.kind, SchemaKind::Table | SchemaKind::View)) {
                                let mut p = path.clone();
                                p.push(n.name.clone());
                                if !self.children.contains_key(&key_of(&conn, &p)) {
                                    self.request_schema(&conn, p);
                                }
                            }
                        }
                        self.children.insert(key_of(&conn, &path), nodes);
                        self.refresh_catalogs();
                        // 只有一个顶层库/schema 时自动展开，少点一下
                        if path.is_empty() {
                            if let Some(first) = self.children.get(&key_of(&conn, &path)).and_then(|v| if v.len() == 1 { v.first().cloned() } else { None }) {
                                let p = vec![first.name.clone()];
                                self.expanded.insert(key_of(&conn, &p));
                                self.request_schema(&conn, p);
                            }
                            // 顶层到达时搜索框里已经有词：接着补取这个连接的各 schema
                            self.prefetch_for_search();
                        }
                    }
                    Err(e) => { self.toast = Some(e); self.toast_ok = false; }
                },
                Event::Sort { tab, col, dir } => self.on_sort(tab, col, dir, cx),
                Event::TableDefs { token, result } => self.on_defs(token, result, cx),
                Event::Reconnected => {
                    self.toast = Some(self.t("reconnected").to_string());
                    self.toast_ok = true;
                }
                Event::Ai(r) => {
                    let conn = if let Modal::Ai(a) = &self.modal { a.conn.clone() } else { None };
                    match r {
                        Ok(text) => {
                            self.pending_tabs.push((conn, sqlkit::ai::extract_sql(&text), "AI".into(), false));
                            self.modal = Modal::None;
                        }
                        Err(e) => {
                            if let Modal::Ai(a) = &mut self.modal {
                                a.busy = false;
                                a.error = Some(e);
                            }
                        }
                    }
                }
                Event::Dump { file, result } => match result {
                    Ok(st) => match file {
                        Some(p) => {
                            self.toast = Some(trf(self.lang, "dump.done", &[&st.tables.to_string(), &st.rows.to_string(), &p.display().to_string()]));
                            self.toast_ok = true;
                        }
                        None => self.transfer_stats = Some(st), // 等目标库执行完（TRANSFER_DONE）再提示
                    },
                    Err(e) => {
                        self.toast = Some(e);
                        self.toast_ok = false;
                    }
                },
                Event::BatchDone { tab: worker::SCHEMA_SYNC, result } => self.on_sync_done(result, cx),
                Event::BatchDone { tab: TRANSFER_BATCH, result } => {
                    if let Err(e) = result {
                        self.toast = Some(e);
                        self.toast_ok = false;
                    }
                }
                Event::BatchDone { tab: TRANSFER_DONE, result } => {
                    if result.is_ok() {
                        if let Some(st) = self.transfer_stats.take() {
                            self.toast = Some(trf(self.lang, "transfer.done", &[&st.tables.to_string(), &st.rows.to_string()]));
                            self.toast_ok = true;
                        }
                        if let Some(c) = self.import_conn.clone() {
                            self.refresh_conn(&c);
                        }
                    }
                }
                Event::BatchDone { tab: _, result } => match result {
                    Ok(_) => {
                        self.toast = Some(trf(self.lang, "import.done", &[&self.import_rows.to_string()]));
                        self.toast_ok = true;
                        if let Some(c) = self.import_conn.clone() {
                            self.refresh_conn(&c);
                        }
                    }
                    Err(e) => { self.toast = Some(e); self.toast_ok = false; }
                },
                Event::Columns { tab, columns } if is_cmp(tab) => self.datacmp_columns(tab, columns),
                Event::Rows { tab, rows } if is_cmp(tab) => self.datacmp_rows(tab, rows),
                Event::Done { tab, result, truncated, .. } if is_cmp(tab) => self.datacmp_done(tab, result, truncated, cx),
                Event::Columns { tab, columns } => {
                    let ix = self.tabs.iter().position(|t| t.id == tab);
                    let layout = ix.map(|i| self.saved_layout(i)).unwrap_or_default();
                    if let Some(t) = ix.map(|i| &self.tabs[i]) {
                        let order = t.order.clone();
                        t.table.update(cx, |table, cx| {
                            table.delegate_mut().set_layout(layout);
                            table.delegate_mut().set_columns(&columns, &order);
                            table.refresh(cx);
                        });
                    }
                }
                Event::Rows { tab: 0, rows } if self.kill_state.is_some() => self.kill_rows(&rows),
                Event::Rows { tab, rows } => pending_rows.entry(tab).or_default().extend(rows),
                Event::Done { tab: 0, result, .. } if self.kill_state.is_some() => self.after_kill(result, cx),
                Event::Done { tab: 0, result, .. } => self.after_update(result, cx),
                Event::Done { tab, cancel, result, elapsed_ms, truncated } => {
                    if !self.tabs.iter().any(|t| t.id == tab && t.cancel.as_ref().is_some_and(|current| current.same_request(&cancel))) { continue; }
                    // 先把积压的行写入，再收尾
                    if let Some(rows) = pending_rows.remove(&tab) {
                        self.append_rows(tab, rows, cx);
                    }
                    self.finish(tab, result, elapsed_ms, truncated, cx);
                    // 重新执行后行变了，打开着的结果内搜索要重扫
                    if self.find_open && self.tabs.get(self.active).is_some_and(|t| t.id == tab) {
                        self.recompute_find(cx);
                    }
                }
                Event::TestResult { ok } => {
                    if let Modal::Conn(f) = &mut self.modal {
                        f.message = Some(match ok {
                            Ok(()) => (true, tr(self.lang, "conn.test_ok").to_string()),
                            Err(e) => (false, e),
                        });
                    }
                }
            }
        }
        for (tab, rows) in pending_rows {
            self.append_rows(tab, rows, cx);
        }
        if dirty {
            cx.notify();
        }
    }

    fn append_rows(&mut self, tab: u64, rows: Vec<Vec<core_db::Value>>, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.iter().find(|t| t.id == tab) {
            t.table.update(cx, |table, cx| {
                let first = table.delegate().buffer.is_empty();
                table.delegate_mut().buffer.push_rows(rows);
                if first {
                    table.delegate_mut().fit_from_sample();
                    table.refresh_header_layout(cx);
                }
                table.refresh(cx);
            });
        }
    }

    fn finish(&mut self, tab: u64, result: Result<ExecSummary, String>, elapsed_ms: u64, truncated: bool, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab) else { return };
        let (sql_for_history, conn) = (self.tabs[ix].queue.front().cloned(), self.tabs[ix].conn.clone());
        let _ = sql_for_history;
        let rows_in_buffer = self.tabs[ix].table.read(cx).delegate().buffer.len() as u64;
        let t = &mut self.tabs[ix];
        t.running = false;
        t.cancel = None;
        t.cancel_pending = false;
        t.cancel_error = None;
        t.started = None;
        match &result {
            Ok(s) => {
                t.error = None;
                t.cancelled = s.cancelled;
                t.affected = s.rows_affected;
                t.summary = Some((rows_in_buffer, elapsed_ms, truncated));
            }
            Err(e) => {
                t.error = Some(e.clone());
                t.queue.clear();
            }
        }
        if let (Some(conn), Some(sql)) = (conn, self.last_sql.remove(&tab)) {
            let _ = self.store.add_history(&HistoryItem { id: 0, conn_id: conn, sql, at_ms: now_ms(), elapsed_ms: elapsed_ms as i64, rows: rows_in_buffer as i64, ok: result.is_ok() });
        }
        if self.explain_tab == Some(tab) {
            self.explain_tab = None;
            if result.is_ok() {
                self.show_plan(tab, cx);
            }
        }
        // 多语句：继续下一条
        if result.is_ok() && !self.tabs[ix].cancelled {
            if let Some(next) = self.tabs[ix].queue.pop_front() {
                self.dispatch(ix, next, cx);
            }
        }
    }
}

// ---------- 连接 / 树 / 标签页 / 执行 ----------
impl Shell {
    fn connect(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.sessions.get(id).is_some_and(|s| s.state != ConnState::Failed(String::new()) && !matches!(s.state, ConnState::Failed(_))) {
            return;
        }
        let Some(cfg) = self.connections.iter().find(|c| c.id == id).cloned() else { return };
        let worker = worker::spawn(cfg, self.events_tx.clone());
        self.sessions.insert(id.to_string(), Session { worker, state: ConnState::Connecting });
        cx.notify();
    }

    fn disconnect(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(s) = self.sessions.remove(id) {
            let _ = s.worker.tx.send(Cmd::Close);
        }
        self.children.retain(|k, _| !(k == id || k.starts_with(&format!("{id}\u{1}"))));
        self.expanded.retain(|k| !(k == id || k.starts_with(&format!("{id}\u{1}"))));
        self.prefetch_requested.retain(|k| !k.starts_with(&format!("{id}\u{1}")));
        cx.notify();
    }

    fn request_schema(&mut self, conn: &str, path: Vec<String>) {
        if let Some(s) = self.sessions.get(conn) {
            let _ = s.worker.tx.send(Cmd::Schema { path });
        }
    }

    /// 侧栏搜索词非空时，给已连上的连接里还没取过表列表的 schema / 库补发加载（复用展开时的 Cmd::Schema）。
    /// 只在搜索时做，不在连接建立时预取全部；判定见 sqlkit::sidebar_prefetch。
    /// Redis 不补取：它的「库」下面是 SCAN 出来的键，16 个库全扫一遍代价太大。
    fn prefetch_for_search(&mut self) {
        use sqlkit::sidebar_prefetch::{SchemaSlot, schemas_to_prefetch};
        let filter = self.search_text();
        let mut slots: Vec<SchemaSlot> = vec![];
        for c in &self.connections {
            if c.engine == Engine::Redis || !self.sessions.get(&c.id).is_some_and(|s| s.state == ConnState::Ready) {
                continue;
            }
            let Some(nodes) = self.children.get(&key_of(&c.id, &[])) else { continue };
            for n in nodes.iter().filter(|n| n.expandable && matches!(n.kind, SchemaKind::Database | SchemaKind::Schema)) {
                let key = key_of(&c.id, std::slice::from_ref(&n.name));
                slots.push(SchemaSlot {
                    conn: &c.id,
                    name: &n.name,
                    loaded: self.children.contains_key(&key),
                    // 已展开但还没到的，展开时已经发过请求
                    requested: self.prefetch_requested.contains(&key) || self.expanded.contains(&key),
                });
            }
        }
        let todo: Vec<(String, String)> = schemas_to_prefetch(&filter, &slots).into_iter().map(|(c, n)| (c.to_string(), n.to_string())).collect();
        drop(slots);
        for (conn, name) in todo {
            let path = vec![name];
            self.prefetch_requested.insert(key_of(&conn, &path));
            self.request_schema(&conn, path);
        }
    }

    fn toggle_node(&mut self, row: &TreeRow, cx: &mut Context<Self>) {
        if row.is_group {
            if !self.collapsed_groups.remove(&row.label) {
                self.collapsed_groups.insert(row.label.clone());
            }
            cx.notify();
            return;
        }
        if row.is_conn {
            if self.sessions.get(&row.conn).is_none_or(|s| matches!(s.state, ConnState::Failed(_))) {
                self.sessions.remove(&row.conn);
                self.connect(&row.conn.clone(), cx);
                return;
            }
        }
        if row.expandable {
            if self.expanded.contains(&row.key) {
                self.expanded.remove(&row.key);
            } else {
                self.expanded.insert(row.key.clone());
                // 搜索补取来的 schema 当时没预取列：展开时重取一次表列表，到达后照常预取列（补全要用）
                let from_search = self.prefetch_requested.remove(&row.key);
                if (!self.children.contains_key(&row.key) || from_search) && !row.is_conn {
                    self.request_schema(&row.conn, row.path.clone());
                }
            }
        }
        cx.notify();
    }

    /// 一个连接（及其已展开的子节点）；被搜索过滤掉则返回空
    fn conn_block(&self, c: &ConnectionConfig, base: usize, filter: &str) -> Vec<TreeRow> {
        let sess = self.sessions.get(&c.id).map(|s| s.state.clone());
        let expanded = self.expanded.contains(&c.id) && matches!(sess, Some(ConnState::Ready));
        let name_hit = filter.is_empty() || c.name.to_lowercase().contains(filter);
        let mut sub = vec![];
        // 搜索时：已经连上的连接，即使折叠着也往下找已加载的层级（否则折叠的连接里有命中的表也搜不到）
        let ready = matches!(sess, Some(ConnState::Ready));
        if expanded || (!filter.is_empty() && ready) {
            self.push_children(c, &[], base + 1, filter, &mut sub);
        }
        if !name_hit && sub.is_empty() && !filter.is_empty() {
            return vec![];
        }
        let mut out = vec![TreeRow {
            key: c.id.clone(),
            depth: base,
            label: c.name.clone(),
            detail: c.engine.label().to_string(),
            icon: IconName::Database,
            conn: c.id.clone(),
            path: vec![],
            expandable: true,
            expanded: expanded || (!filter.is_empty() && !sub.is_empty()),
            is_conn: true,
            color: c.color,
            state: sess,
            pk: false,
            is_group: false,
        }];
        out.extend(sub);
        out
    }

    fn rows(&self) -> Vec<TreeRow> {
        let filter = self.search_text().to_lowercase();
        let mut out = vec![];
        // 没有分组的连接在前，然后是各个分组（按首次出现的顺序）
        for c in self.connections.iter().filter(|c| c.group.trim().is_empty()) {
            out.extend(self.conn_block(c, 0, &filter));
        }
        let mut groups: Vec<&str> = vec![];
        for c in &self.connections {
            let g = c.group.trim();
            if !g.is_empty() && !groups.contains(&g) {
                groups.push(g);
            }
        }
        for g in groups {
            let blocks: Vec<TreeRow> = self.connections.iter().filter(|c| c.group.trim() == g).flat_map(|c| self.conn_block(c, 1, &filter)).collect();
            if blocks.is_empty() && !filter.is_empty() {
                continue;
            }
            let count = self.connections.iter().filter(|c| c.group.trim() == g).count();
            // 搜索时自动展开分组，方便看到命中项
            let expanded = !self.collapsed_groups.contains(g) || !filter.is_empty();
            out.push(TreeRow { key: format!("group\u{2}{g}"), depth: 0, label: g.to_string(), detail: count.to_string(), icon: IconName::Folder, conn: String::new(), path: vec![], expandable: true, expanded, is_conn: false, color: 0, state: None, pk: false, is_group: true });
            if expanded {
                out.extend(blocks);
            }
        }
        out
    }

    fn push_children(&self, c: &ConnectionConfig, path: &[String], depth: usize, filter: &str, out: &mut Vec<TreeRow>) {
        let Some(nodes) = self.children.get(&key_of(&c.id, path)) else { return };
        for n in nodes {
            let mut p = path.to_vec();
            p.push(n.name.clone());
            let key = key_of(&c.id, &p);
            let expanded = n.expandable && self.expanded.contains(&key);
            let hit = filter.is_empty() || n.name.to_lowercase().contains(filter);
            let mut sub = vec![];
            // 搜索时折叠的容器也往下找（只找已经加载过的层级：没展开过的 schema 还没取过表列表，push_children 会直接返回）
            if expanded || (!filter.is_empty() && n.expandable) {
                self.push_children(c, &p, depth + 1, filter, &mut sub);
            }
            // 过滤：自己的名字命中、或有命中的子孙才保留；没有任何命中的 schema / 库容器也要隐藏，
            // 否则搜 orders 时每个连接下都留着一个空的 main / temp，整条连接也就无法被「没有命中」过滤掉
            if !filter.is_empty() && !hit && sub.is_empty() {
                continue;
            }
            let icon = match n.kind {
                SchemaKind::Database | SchemaKind::Schema => IconName::Folder,
                SchemaKind::Table => IconName::Table,
                SchemaKind::View => IconName::Eye,
                SchemaKind::Column => if n.primary_key { IconName::Key } else { IconName::Columns3 },
                SchemaKind::Index => IconName::Zap,
                SchemaKind::ForeignKey => IconName::Link,
            };
            out.push(TreeRow {
                key,
                depth,
                label: n.name.clone(),
                detail: n.detail.clone(),
                icon,
                conn: c.id.clone(),
                path: p,
                expandable: n.expandable,
                expanded: expanded || (!filter.is_empty() && !sub.is_empty()),
                is_conn: false,
                color: 0,
                state: None,
                pk: n.primary_key,
                is_group: false,
            });
            out.extend(sub);
        }
    }

    fn search_text(&self) -> String {
        // InputState 在 render 时才有 cx；这里用缓存的最近值
        self.search_cache.clone()
    }

    fn new_tab(&mut self, conn: Option<String>, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_tab;
        self.next_tab += 1;
        let lang = self.lang;
        let placeholder = tr(lang, "editor.placeholder");
        let sql = sql.to_string();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql".to_string())
                .line_number(true)
                .soft_wrap(false)
                .placeholder(placeholder)
                .default_value(sql)
        });
        let catalog = std::rc::Rc::new(std::cell::RefCell::new(crate::completion::Catalog::default()));
        editor.update(cx, |state, _| {
            state.lsp_mut().completion_provider = Some(std::rc::Rc::new(crate::completion::SqlCompletion { catalog: catalog.clone() }));
        });
        let empty = tr(lang, "result.empty");
        let events = self.events_tx.clone();
        let table = cx.new(|cx| TableState::new(GridDelegate::new(ROW_LIMIT, empty.into(), id, events), window, cx).col_resizable(true).sortable(true).cell_selectable(true).row_header(true));
        let filter_ph = tr(lang, "grid.filter");
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(filter_ph));
        let mut subs = vec![];
        subs.push(cx.subscribe(&editor, move |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                this.refresh_lint(id, cx);
            }
        }));
        subs.push(cx.subscribe_in(&filter, window, move |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                if let Some(ix) = this.tabs.iter().position(|t| t.id == id) {
                    this.requery(ix, cx);
                }
            }
        }));
        subs.push(cx.subscribe(&table, move |this, _, ev: &TableEvent, cx| {
            let row = match ev {
                TableEvent::SelectRow(r) | TableEvent::SelectCell(r, _) => Some(*r),
                TableEvent::ClearSelection => None,
                _ => return,
            };
            if let Some(t) = this.tabs.iter_mut().find(|t| t.id == id) {
                t.selected = row;
                this.edit = None;
                if row.is_some() {
                    this.detail_open = true;
                    this.ensure_pk_loaded(cx);
                }
                cx.notify();
            }
        }));
        let n = self.tabs.len() + 1;
        self.tabs.push(Tab { id, title: n.to_string(), conn, editor, table, running: false, cancel: None, cancel_pending: false, cancel_error: None, started: None, queue: VecDeque::new(), summary: None, affected: None, error: None, cancelled: false, base_sql: None, order: vec![], filter, selected: None, lint: (0, 0, 0), applied_filter: String::new(), catalog, _subs: subs });
        self.refresh_lint(id, cx);
        self.refresh_catalogs();
        self.active = self.tabs.len() - 1;
        cx.notify();
    }

    /// 标签页右键菜单：关闭 / 关闭其他 / 关闭右侧。下标计算在 sqlkit::tabs（纯函数，已单测）。
    fn close_tabs(&mut self, mode: sqlkit::tabs::CloseMode, target: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((keep, pos)) = sqlkit::tabs::close_plan(self.tabs.len(), target, self.active, mode) else { return };
        for ix in (0..self.tabs.len()).filter(|i| !keep.contains(i)) {
            self.stop(ix); // 正在跑的查询先取消
        }
        let old = std::mem::take(&mut self.tabs);
        self.tabs = old.into_iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|(_, t)| t).collect();
        // 这些状态里存的是标签下标，关闭后会指错标签
        self.edit = None;
        self.pending_filter_clear = None;
        self.refilter_after_clear = None;
        self.update_origin = None;
        if self.tabs.is_empty() {
            self.new_tab(None, "", window, cx);
        }
        self.active = pos.min(self.tabs.len() - 1);
        cx.notify();
    }

    /// 复制标签：同一个连接、同样的 SQL，新开在最后并选中
    fn duplicate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get(ix) else { return };
        let (conn, sql) = (t.conn.clone(), t.editor.read(cx).value().to_string());
        self.new_tab(conn, &sql, window, cx);
    }

    /// 关一个标签：和右键菜单走同一套逻辑（sqlkit::tabs::close_plan 已单测）。
    /// 原来这里只做 `active.min(len - 1)`：关掉活动标签之前的标签时，选中会指到另一个标签。
    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tabs(sqlkit::tabs::CloseMode::This, ix, window, cx);
    }

    fn stop(&mut self, ix: usize) {
        let Some(t) = self.tabs.get_mut(ix) else { return };
        t.queue.clear();
        if !t.running || t.cancel_pending { return; }
        let Some(cancel) = t.cancel.clone() else { return };
        if cancel.cancel_queued() {
            t.running = false;
            t.cancel = None;
            t.started = None;
            t.cancelled = true;
            t.cancel_error = None;
            self.last_sql.remove(&t.id);
            return;
        }
        if !cancel.request() { return; }
        t.cancel_pending = true;
        t.cancel_error = None;
        let events = self.events_tx.clone();
        let tab = t.id;
        std::thread::spawn(move || {
            let result = cancel.invoke();
            let _ = events.send(Event::CancelResult { tab, cancel, result });
        });
    }


    /// 当前活动标签用的连接 id：标签绑定的，否则第一个已连接的
    fn tab_conn(&self, ix: usize) -> Option<String> {
        let t = self.tabs.get(ix)?;
        t.conn.clone().filter(|c| self.sessions.contains_key(c))
    }

    fn run(&mut self, all: bool, confirmed: bool, cx: &mut Context<Self>) {
        let ix = self.active;
        let Some(t) = self.tabs.get(ix) else { return };
        if t.running {
            return;
        }
        let text = t.editor.read(cx).value().to_string();
        let cursor = {
            let pos = t.editor.read(cx).cursor_position();
            let mut off = 0usize;
            for (i, line) in text.split_inclusive('\n').enumerate() {
                if i as u32 == pos.line {
                    off += line.char_indices().nth(pos.character as usize).map(|(b, _)| b).unwrap_or(line.len());
                    break;
                }
                off += line.len();
            }
            off.min(text.len())
        };
        let engine = self.tab_conn(ix).and_then(|c| self.connections.iter().find(|x| x.id == c)).map(|c| c.engine);
        let is_redis = engine == Some(Engine::Redis);
        let stmts: Vec<String> = if is_redis {
            // Redis：一行一条命令；单条执行取光标所在行
            if all {
                core_db::redis_cmd::split_lines(&text)
            } else {
                let line = text[..cursor].matches('\n').count();
                text.lines().nth(line).map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(|l| vec![l.to_string()]).unwrap_or_default()
            }
        } else {
            // MySQL 的反斜杠转义和 `#` 注释要按方言切，否则一条语句会被从中间切开
            let d = engine.map(|e| e.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
            if all {
                sqlkit::split::split_for(d, &text).into_iter().map(|s| s.text).collect()
            } else {
                sqlkit::split::at_cursor_for(d, &text, cursor).map(|s| vec![s.text]).unwrap_or_default()
            }
        };
        if stmts.is_empty() {
            return;
        }
        // SQL 参数：有 `:name` 就先弹窗填值；确认后带着值再进来，代入后继续
        let stmts: Vec<String> = if is_redis {
            stmts
        } else {
            let d = engine.map(|e| e.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
            let names = Self::collect_params(d, &stmts);
            if names.is_empty() {
                self.params_ready = None;
                stmts
            } else if let Some(vals) = self.params_ready.take() {
                stmts.iter().map(|s| sqlkit::params::substitute(s, d, &vals)).collect()
            } else {
                // 开窗要用 window，等下一次 render 再开（和 pending_filter_clear 同一套路）
                self.pending_params = Some((names, all));
                cx.notify();
                return;
            }
        };
        let stmts: Vec<String> = if std::mem::take(&mut self.explain_next) {
            let engine = self.tab_conn(ix).and_then(|c| self.connections.iter().find(|x| x.id == c)).map(|c| c.engine);
            let prefix = match engine {
                Some(Engine::Sqlite) => "EXPLAIN QUERY PLAN ",
                _ => "EXPLAIN ",
            };
            if engine == Some(Engine::Redis) {
                self.toast = Some(self.t("toast.redis_no_explain").to_string());
                self.toast_ok = false;
                cx.notify();
                return;
            }
            self.explain_tab = self.tabs.get(ix).map(|t| t.id);
            stmts.into_iter().take(1).map(|s| format!("{prefix}{s}")).collect()
        } else {
            self.explain_tab = None;
            stmts
        };
        let Some(conn) = self.tab_conn(ix) else {
            self.toast = Some(tr(self.lang, "sidebar.empty_hint").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        };
        let access = self.connections.iter().find(|c| c.id == conn).map(|c| c.access).unwrap_or_default();
        for s in &stmts {
            let kind = if is_redis { core_db::redis_cmd::redis_kind(s) } else { classify(s) };
            if !access.allows(kind) {
                let msg = if access == AccessMode::ReadOnly { "blocked.readonly" } else { "blocked.mode" };
                self.tabs[ix].error = Some(tr(self.lang, msg).to_string());
                cx.notify();
                return;
            }
            if kind == Kind::Destructive && !confirmed {
                self.modal = Modal::Confirm { tab: ix, sql: s.clone(), all };
                cx.notify();
                return;
            }
        }
        // 单条 SELECT：记为排序/过滤的基准（清掉旧的排序与过滤）
        if !is_redis && stmts.len() == 1 && matches!(sqlkit::classify::leading_keyword(&stmts[0]).as_str(), "select" | "with") {
            self.tabs[ix].base_sql = Some(stmts[0].clone());
            self.tabs[ix].applied_filter.clear();
            self.tabs[ix].order.clear();
            self.pending_filter_clear = Some(ix);
        } else if stmts.len() == 1 {
            self.tabs[ix].base_sql = None;
        }
        self.tabs[ix].selected = None;
        self.edit = None;
        let mut q: VecDeque<String> = stmts.into();
        let first = q.pop_front().unwrap();
        self.tabs[ix].queue = q;
        self.dispatch(ix, first, cx);
    }

    fn dispatch(&mut self, ix: usize, sql: String, cx: &mut Context<Self>) {
        let Some(conn) = self.tab_conn(ix) else { return };
        let Some(sess) = self.sessions.get(&conn) else { return };
        let t = &mut self.tabs[ix];
        let cancel = QueryCancel::default();
        t.running = true;
        t.cancel = Some(cancel.clone());
        t.cancel_pending = false;
        t.cancel_error = None;
        t.started = None;
        t.error = None;
        t.summary = None;
        t.affected = None;
        t.cancelled = false;
        t.table.update(cx, |table, cx| {
            table.delegate_mut().reset(ROW_LIMIT);
            table.refresh(cx);
        });
        self.last_sql.insert(t.id, sql.clone());
        let tab = t.id;
        if sess.worker.tx.send(Cmd::Execute { tab, sql, limit: ROW_LIMIT, cancel }).is_err() {
            // #24：工作线程已退出，不会再发 Done；不能让标签永久停留在执行中。
            let error = self.t("err.target_closed").to_string();
            if let Some(sess) = self.sessions.get_mut(&conn) {
                sess.state = ConnState::Failed(error.clone());
                sess.worker.cancel = None;
            }
            self.finish(tab, Err(error), 0, false, cx);
        }
        cx.notify();
    }

    fn open_table(&mut self, row: &TreeRow, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cfg) = self.connections.iter().find(|c| c.id == row.conn) else { return };
        if cfg.engine == Engine::Redis {
            let [db, key] = row.path.as_slice() else { return };
            let cmd = core_db::redis_cmd::read_command(&row.detail, key);
            let n = db.trim_start_matches("db").to_string();
            self.new_tab(Some(row.conn.clone()), &cmd, window, cx);
            // 先切到该库，再执行读取命令（驱动的当前库可能被别处的树展开改过）
            let ix = self.tabs.len() - 1;
            self.tabs[ix].queue.push_back(cmd);
            self.dispatch(ix, format!("SELECT {n}"), cx);
            return;
        }
        let d = cfg.engine.dialect();
        let name = match (cfg.engine, row.path.as_slice()) {
            (Engine::Sqlite, [_, t]) => d.quote_ident(t),
            (_, [s, t]) => format!("{}.{}", d.quote_ident(s), d.quote_ident(t)),
            _ => return,
        };
        let sql = sqlkit::paging::table_preview_sql(&name);
        self.new_tab(Some(row.conn.clone()), &sql, window, cx);
        self.run(false, true, cx);
    }

    fn set_lang(&mut self, lang: Lang, cx: &mut Context<Self>) {
        self.lang = lang;
        self.lang_refresh = true;
        let _ = self.store.set_setting("lang", lang.code());
        cx.notify();
    }

    fn set_theme(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(p) = palette::by_id(id) else { return };
        self.theme_id = id.to_string();
        let _ = self.store.set_setting("theme_id", id);
        crate::theme::apply(cx, p);
        cx.notify();
    }

    /// 深/浅切换：在 db_boy 的两套之间换；当前是别的预设时，按明暗切到对应的 db_boy 主题
    fn set_dark(&mut self, dark: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.set_theme(if dark { "db_boy-dark" } else { "db_boy-light" }, cx);
    }

    fn is_dark(&self) -> bool {
        palette::by_id(&self.theme_id).map(|p| p.dark).unwrap_or(true)
    }
}

// ---------- 行详情 / 编辑 ----------
impl Shell {
    fn target_of(&self, ix: usize) -> Option<(ConnectionConfig, sqlkit::target::TableRef)> {
        let t = self.tabs.get(ix)?;
        let base = t.base_sql.as_ref()?;
        let cfg = self.connections.iter().find(|c| Some(&c.id) == t.conn.as_ref())?.clone();
        Some((cfg, sqlkit::target::single_table(base)?))
    }

    fn schema_path_of(cfg: &ConnectionConfig, t: &sqlkit::target::TableRef) -> Vec<String> {
        let schema = t.schema.clone().unwrap_or_else(|| match cfg.engine {
            Engine::Sqlite | Engine::DuckDb => "main".into(),
            Engine::Postgres => "public".into(),
            Engine::Mysql => cfg.database.clone(),
            Engine::ClickHouse => if cfg.database.is_empty() { "default".into() } else { cfg.database.clone() },
            Engine::Redis => "db0".into(),
        });
        vec![schema, t.name.clone()]
    }

    /// 选中行时顺手把这张表的结构读进缓存，用来找主键
    fn ensure_pk_loaded(&mut self, _cx: &mut Context<Self>) {
        if let Some((cfg, t)) = self.target_of(self.active) {
            let path = Self::schema_path_of(&cfg, &t);
            if !self.children.contains_key(&key_of(&cfg.id, &path)) {
                self.request_schema(&cfg.id, path);
            }
        }
    }

    /// Ok(主键列) / Err(原因 i18n 键)
    fn editable_keys(&self, ix: usize) -> Result<Vec<String>, &'static str> {
        let Some((cfg, t)) = self.target_of(ix) else { return Err("edit.not_single") };
        if !cfg.access.allows(Kind::Write) {
            return Err("blocked.readonly");
        }
        let path = Self::schema_path_of(&cfg, &t);
        let Some(nodes) = self.children.get(&key_of(&cfg.id, &path)) else { return Err("edit.loading") };
        let pks: Vec<String> = nodes.iter().filter(|n| n.kind == SchemaKind::Column && n.primary_key).map(|n| n.name.clone()).collect();
        if pks.is_empty() { Err("edit.no_pk") } else { Ok(pks) }
    }

    fn row_values(&self, ix: usize, row: usize, cx: &App) -> Option<(Vec<String>, Vec<core_db::Value>)> {
        let t = self.tabs.get(ix)?;
        let tbl = t.table.read(cx);
        let d = tbl.delegate();
        let r = d.buffer.row(row)?;
        Some((d.columns.iter().map(|c| c.name.to_string()).collect(), r.clone()))
    }

    fn start_edit(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.active;
        let Some((_, vals)) = self.row_values(ix, row, cx) else { return };
        let cur = match &vals[col] {
            core_db::Value::Null => String::new(),
            v => v.display(),
        };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(cur));
        cx.subscribe_in(&input, window, move |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                this.commit_edit(cx);
            }
        })
        .detach();
        let h = input.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| h.focus(window, cx));
        self.edit = Some(EditState { tab: ix, row, col, input });
        cx.notify();
    }

    fn commit_edit(&mut self, cx: &mut Context<Self>) {
        let Some(e) = &self.edit else { return };
        let text = e.input.read(cx).value().to_string();
        let (tab, row, col) = (e.tab, e.row, e.col);
        let Some((_, vals)) = self.row_values(tab, row, cx) else { return };
        let lit = vals[col].lit_like(&text);
        self.preview_update(tab, row, col, lit, cx);
    }

    fn preview_update(&mut self, tab: usize, row: usize, col: usize, lit: sqlkit::dml::Lit, cx: &mut Context<Self>) {
        let keys = match self.editable_keys(tab) {
            Ok(k) => k,
            Err(k) => {
                self.toast = Some(tr(self.lang, k).to_string());
                self.toast_ok = false;
                cx.notify();
                return;
            }
        };
        let Some((cfg, t)) = self.target_of(tab) else { return };
        let Some((names, vals)) = self.row_values(tab, row, cx) else { return };
        let d = cfg.engine.dialect();
        let mut key: Vec<(&str, sqlkit::dml::Lit)> = vec![];
        for k in &keys {
            let Some(i) = names.iter().position(|n| n == k) else {
                self.toast = Some(format!("{}: {k}", tr(self.lang, "edit.no_pk")));
                self.toast_ok = false;
                cx.notify();
                return;
            };
            let Some(l) = vals[i].to_lit() else {
                self.toast = Some(tr(self.lang, "edit.no_pk").to_string());
                self.toast_ok = false;
                cx.notify();
                return;
            };
            key.push((names[i].as_str(), l));
        }
        let table_sql = sqlkit::dml::qualified(d, t.schema.as_deref(), &t.name);
        match sqlkit::dml::build_update_in(d, &table_sql, &[(names[col].as_str(), lit)], &key) {
            Ok(sql) => {
                self.edit = None;
                self.modal = Modal::EditPreview { tab, sql };
            }
            Err(e) => { self.toast = Some(e); self.toast_ok = false; }
        }
        cx.notify();
    }

    fn apply_update(&mut self, tab: usize, sql: String, cx: &mut Context<Self>) {
        self.modal = Modal::None;
        self.update_origin = Some(tab);
        if let Some(conn) = self.tab_conn(tab) {
            if let Some(s) = self.sessions.get(&conn) {
                let _ = s.worker.tx.send(Cmd::Execute { tab: 0, sql, limit: 1, cancel: QueryCancel::default() });
            }
        }
        cx.notify();
    }

    fn after_update(&mut self, result: Result<ExecSummary, String>, cx: &mut Context<Self>) {
        match result {
            Ok(s) if s.rows_affected == Some(0) => { self.toast = Some(trf(self.lang, "result.affected", &["0"])); self.toast_ok = false; }
            Ok(s) => {
                self.toast = Some(match s.rows_affected {
                    Some(n) if n > 1 => trf(self.lang, "toast.updated_n", &[&i18n::fmt_count(self.lang, n)]),
                    _ => tr(self.lang, "toast.updated").to_string(),
                });
                self.toast_ok = true;
                if let Some(ix) = self.update_origin.take() {
                    let keep = self.tabs.get(ix).and_then(|t| t.selected);
                    self.requery(ix, cx);
                    if let Some(t) = self.tabs.get_mut(ix) {
                        t.selected = keep;
                    }
                }
            }
            Err(e) => { self.toast = Some(e); self.toast_ok = false; }
        }
        cx.notify();
    }

    /// 把错误字符串里带翻译键的片段按当前语言翻译；没有对应译文就用片段里自带的默认文案
    fn loc(&self, s: &str) -> String {
        sqlkit::errcode::replace(s, |default, key, args| match i18n::lookup(self.lang, key) {
            Some(t) => i18n::fill(t, args),
            None => default.to_string(),
        })
    }

    fn copy_text(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast = Some(tr(self.lang, "toast.copied").to_string());
        self.toast_ok = true;
        cx.notify();
    }

    /// Esc：由内到外一层层关，一次只关一层（查找条 → 单元格编辑 → 弹窗 → 行详情面板）。
    fn on_escape(&mut self, cx: &mut Context<Self>) {
        if self.find_open && matches!(self.modal, Modal::None) && self.edit.is_none() {
            self.close_find(cx);
            return;
        }
        if self.edit.is_some() {
            self.edit = None;
            cx.notify();
            return;
        }
        if !matches!(self.modal, Modal::None) {
            self.modal = Modal::None;
            self.toast = None;
            cx.notify();
            return;
        }
        // 最外层：右侧行详情面板（有选中行时才显示）
        if self.detail_open && self.tabs.get(self.active).is_some_and(|t| t.selected.is_some()) {
            self.detail_open = false;
            cx.notify();
        }
    }

    fn render_detail(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ix = self.active;
        let t = self.tabs.get(ix)?;
        let row = t.selected?;
        if !self.detail_open {
            return None;
        }
        let (names, vals) = self.row_values(ix, row, cx)?;
        let types: Vec<String> = t.table.read(cx).delegate().types.clone();
        let theme = cx.theme().clone();
        let keys = self.editable_keys(ix);
        let pk_names: Vec<String> = keys.clone().unwrap_or_default();
        let note = match &keys {
            Err(k) if *k != "edit.loading" => Some(self.t(k)),
            _ => None,
        };
        let json = {
            let body: Vec<String> = names.iter().zip(&vals).map(|(n, v)| format!("  \"{}\": {}", n.replace('"', "\\\""), match v {
                core_db::Value::Null => "null".to_string(),
                core_db::Value::Int(i) => i.to_string(),
                core_db::Value::Float(f) => f.to_string(),
                core_db::Value::Bool(b) => b.to_string(),
                core_db::Value::Json(s) => s.to_string(),
                other => format!("\"{}\"", other.display().replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")),
            })).collect();
            format!("{{\n{}\n}}", body.join(",\n"))
        };
        let editing = self.edit.as_ref().map(|e| (e.row, e.col, e.input.clone()));
        let can_edit = keys.is_ok();
        Some(
            v_flex()
                .w(px(340.))
                .h_full()
                .flex_shrink_0()
                // 点面板以外的地方关闭；不拦截这次点击，点别的行仍会选中它并重新打开面板
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.detail_open = false;
                    this.edit = None;
                    cx.notify();
                }))
                .border_l_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .child(
                    h_flex()
                        .h(px(44.))
                        .px_3()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(trf(self.lang, "detail.title", &[&(row + 1).to_string()])))
                        .child(Button::new("copy-row").ghost().small().icon(IconName::Copy).tooltip(self.t("detail.copy_row")).on_click(cx.listener(move |this, _, _, cx| this.copy_text(json.clone(), cx))))
                        .child(Button::new("close-detail").ghost().small().icon(IconName::X).on_click(cx.listener(|this, _, _, cx| {
                            this.detail_open = false;
                            this.edit = None;
                            cx.notify();
                        }))),
                )
                .when_some(note, |d, n| d.child(div().px_3().py_2().text_xs().text_color(theme.muted_foreground).child(n)))
                .child(
                    v_flex().id("detail-scroll").flex_1().overflow_y_scroll().p_2().gap_0p5().children(names.into_iter().zip(vals).enumerate().map(|(ci, (name, v))| {
                        let is_pk = pk_names.contains(&name);
                        let ty = types.get(ci).cloned().unwrap_or_default();
                        let bytes: Option<std::sync::Arc<[u8]>> = if let core_db::Value::Bytes(b) = &v { Some(b.clone()) } else { None };
                        // 二进制复制出完整十六进制，不是网格里截断的前 32 字节
                        let text = match &bytes {
                            Some(b) => sqlkit::hexview::to_hex(b),
                            None => v.to_plain(),
                        };
                        let is_null = v.is_null();
                        let editing_this = editing.as_ref().filter(|(r, c, _)| *r == row && *c == ci).map(|(_, _, i)| i.clone());
                        let copy_text = text.clone();
                        let fgroup = SharedString::from(format!("field-{ci}"));
                        v_flex()
                            .group(fgroup.clone())
                            .gap_1()
                            .px_2()
                            .py_2()
                            .rounded(px(5.))
                            .hover(|s| s.bg(theme.muted))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(div().text_xs().font_weight(FontWeight::MEDIUM).child(name.clone()))
                                    .when(is_pk, |d| d.child(Icon::new(IconName::Key).size_3().text_color(theme.primary)))
                                    .child(div().text_xs().font_family(crate::theme::MONO).text_color(theme.muted_foreground.opacity(0.75)).child(ty))
                                    .child(div().flex_1())
                                    .child(h_flex().gap_0p5().when(editing_this.is_none(), |d| d.invisible().group_hover(fgroup.clone(), |s| s.visible())).child(h_flex().gap_0p5().when(can_edit && !is_pk && editing_this.is_none(), |d| {
                                        d.child(Button::new(("edit-f", ci)).ghost().xsmall().icon(IconName::Pencil).tooltip(self.t("detail.edit")).on_click(cx.listener(move |this, _, w, cx| this.start_edit(row, ci, w, cx))))
                                            .child(Button::new(("null-f", ci)).ghost().xsmall().label("NULL").tooltip(self.t("detail.set_null")).on_click(cx.listener(move |this, _, _, cx| this.preview_update(ix, row, ci, sqlkit::dml::Lit::Null, cx))))
                                    })
                                    .child(Button::new(("copy-f", ci)).ghost().xsmall().icon(IconName::Copy).tooltip(self.t("detail.copy_value")).on_click(cx.listener(move |this, _, _, cx| this.copy_text(copy_text.clone(), cx)))))),
                            )
                            .child(match editing_this {
                                Some(input) => Input::new(&input).into_any_element(),
                                None if bytes.is_some() => self.render_bytes_block(bytes.as_deref().unwrap_or(&[]), theme.muted, theme.muted_foreground),
                                None => div()
                                    .font_family(crate::theme::MONO)
                                    .text_sm()
                                    .max_h(px(160.))
                                    .overflow_hidden()
                                    .when(is_null, |d| d.italic().text_color(theme.muted_foreground.opacity(0.6)))
                                    .child(if is_null { "NULL".to_string() } else { text })
                                    .into_any_element(),
                            })
                    })),
                )
                .into_any_element(),
        )
    }
}

// ---------- 排序 / 过滤（下推给数据库）----------
impl Shell {
    fn on_sort(&mut self, tab: u64, col: usize, dir: u8, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab) else { return };
        let name = self.tabs[ix].table.read(cx).delegate().columns.get(col).map(|c| c.name.to_string());
        let Some(name) = name else { return };
        self.tabs[ix].order = match dir {
            1 => vec![(name, false)],
            2 => vec![(name, true)],
            _ => vec![],
        };
        self.requery(ix, cx);
    }

    /// 按当前的排序 + 过滤重新执行（基于 base_sql）。
    fn requery(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get(ix) else { return };
        if t.running {
            return;
        }
        let Some(base) = t.base_sql.clone() else { return };
        let Some(conn) = self.tab_conn(ix) else { return };
        let dialect = self.connections.iter().find(|c| c.id == conn).map(|c| c.engine.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
        let filter = t.filter.read(cx).value().to_string();
        let q = sqlkit::paging::Query { base, filter: Some(filter.clone()), order: t.order.clone(), limit: None, offset: 0 };
        // 结果里有重名列（`select * from a join b`）时先拦下并说明，不把看不出原因的数据库报错丢给用户
        let names: Vec<String> = t.table.read(cx).delegate().columns.iter().map(|c| c.name.to_string()).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        match sqlkit::paging::check_columns(dialect, &names, &q).and_then(|_| sqlkit::paging::build(dialect, &q)) {
            Ok(sql) => {
                self.tabs[ix].applied_filter = filter;
                self.tabs[ix].queue.clear();
                self.dispatch(ix, sql, cx);
            }
            Err(e) => {
                self.tabs[ix].error = Some(e);
                cx.notify();
            }
        }
    }

    fn clear_filter(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.pending_filter_clear = Some(ix);
        cx.notify();
        // 清空输入框要等下一次 render（那里有 window），随后再重新执行
        self.refilter_after_clear = Some(ix);
    }
}

// ---------- 连接表单 ----------
impl Shell {
    fn open_conn_form(&mut self, editing: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let existing = editing.as_ref().and_then(|id| self.connections.iter().find(|c| c.id == *id)).cloned();
        let l = self.lang;
        let mk = |window: &mut Window, cx: &mut Context<Self>, ph: &'static str, v: String| cx.new(|cx| InputState::new(window, cx).placeholder(tr(l, ph)).default_value(v));
        let c = existing.clone().unwrap_or_else(|| ConnectionConfig::new("", "", Engine::Postgres));
        let url = mk(window, cx, "conn.url_hint", String::new());
        let name = mk(window, cx, "conn.name", c.name.clone());
        let host = mk(window, cx, "conn.host", c.host.clone());
        let port = mk(window, cx, "conn.port", c.port.map(|p| p.to_string()).unwrap_or_default());
        let user = mk(window, cx, "conn.user", c.user.clone());
        let password = cx.new(|cx| InputState::new(window, cx).placeholder(tr(l, "conn.password")).masked(true).default_value(c.password.clone()));
        let database = mk(window, cx, "conn.database", c.database.clone());
        let group = mk(window, cx, "conn.group", c.group.clone());
        let ssh = c.ssh.clone();
        let ssh_host = mk(window, cx, "ssh.host", ssh.as_ref().map(|s| s.host.clone()).unwrap_or_default());
        let ssh_port = mk(window, cx, "ssh.port", ssh.as_ref().map(|s| s.port.to_string()).unwrap_or_else(|| "22".into()));
        let ssh_user = mk(window, cx, "ssh.user", ssh.as_ref().map(|s| s.user.clone()).unwrap_or_default());
        let ssh_key = mk(window, cx, "ssh.key", ssh.as_ref().and_then(|s| s.key_path.clone()).unwrap_or_default());
        let ssl_root_cert = mk(window, cx, "ssl.root_cert", c.ssl_root_cert.clone());
        // 粘贴 URL → 自动填充其余字段
        cx.subscribe_in(&url, window, |this, state, ev: &InputEvent, window, cx| {
            if !matches!(ev, InputEvent::Change) {
                return;
            }
            let text = state.read(cx).value().to_string();
            if let Ok(cfg) = ConnectionConfig::from_url("", &text) {
                if let Modal::Conn(f) = &mut this.modal {
                    f.engine = cfg.engine;
                    let set = |s: &Entity<InputState>, v: String, window: &mut Window, cx: &mut Context<Self>| s.update(cx, |s, cx| s.set_value(v, window, cx));
                    set(&f.name, cfg.name.clone(), window, cx);
                    set(&f.host, cfg.host.clone(), window, cx);
                    set(&f.port, cfg.port.map(|p| p.to_string()).unwrap_or_default(), window, cx);
                    set(&f.user, cfg.user.clone(), window, cx);
                    set(&f.password, cfg.password.clone(), window, cx);
                    set(&f.database, cfg.database.clone(), window, cx);
                    f.ssl_mode = sqlkit::sslmode::canonical(&cfg.ssl_mode);
                    set(&f.ssl_root_cert, cfg.ssl_root_cert.clone(), window, cx);
                    cx.notify();
                }
            }
        })
        .detach();
        // 任何一个输入框里按回车就保存（和 AI 弹窗、命令面板一致）；新建时先聚焦「粘贴连接 URL」框，编辑时聚焦名称
        for input in [&url, &name, &host, &port, &user, &password, &database, &group, &ssh_host, &ssh_port, &ssh_user, &ssh_key, &ssl_root_cert] {
            cx.subscribe_in(input, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.save_form(cx);
                }
            })
            .detach();
        }
        let first = if existing.is_some() { &name } else { &url };
        first.update(cx, |s, cx| s.focus(window, cx));
        self.modal = Modal::Conn(Box::new(ConnForm { editing, engine: c.engine, access: c.access, color: if existing.is_some() { c.color } else { COLORS[self.connections.len() % COLORS.len()] }, url, name, host, port, user, password, database, group, ssh_on: ssh.is_some(), ssh_host, ssh_port, ssh_user, ssh_key, ssl_mode: sqlkit::sslmode::canonical(&c.ssl_mode), ssl_root_cert, message: None }));
        cx.notify();
    }

    fn form_config(&self, f: &ConnForm, cx: &App) -> ConnectionConfig {
        let id = f.editing.clone().unwrap_or_else(|| format!("c{}", now_ms()));
        let v = |s: &Entity<InputState>| s.read(cx).value().to_string();
        let mut c = ConnectionConfig::new(id, v(&f.name), f.engine);
        c.host = v(&f.host);
        c.port = v(&f.port).parse().ok().or(f.engine.default_port());
        c.user = v(&f.user);
        c.password = v(&f.password);
        c.database = v(&f.database);
        c.group = v(&f.group);
        c.color = f.color;
        c.access = f.access;
        if f.ssh_on && !f.engine.is_file() {
            let mut sc = core_db::SshConfig::new(v(&f.ssh_host));
            sc.port = v(&f.ssh_port).parse().unwrap_or(22);
            sc.user = v(&f.ssh_user);
            sc.key_path = Some(v(&f.ssh_key)).filter(|k| !k.is_empty());
            c.ssh = Some(sc);
        }
        if matches!(f.engine, Engine::Postgres | Engine::Mysql) {
            c.ssl_mode = f.ssl_mode.to_string();
            c.ssl_root_cert = if sqlkit::sslmode::uses_root_cert(f.ssl_mode) { v(&f.ssl_root_cert).trim().to_string() } else { String::new() };
        }
        if c.name.trim().is_empty() {
            c.name = if f.engine.is_file() { c.database.rsplit('/').next().unwrap_or("sqlite").to_string() } else { c.host.clone() };
        }
        c
    }

    fn save_form(&mut self, cx: &mut Context<Self>) {
        let Modal::Conn(f) = &self.modal else { return };
        let cfg = self.form_config(f, cx);
        if let Err(e) = self.store.save_connection(&cfg) {
            self.toast = Some(e);
            self.toast_ok = false;
            return;
        }
        match self.connections.iter_mut().find(|c| c.id == cfg.id) {
            Some(slot) => *slot = cfg.clone(),
            None => self.connections.push(cfg.clone()),
        }
        self.disconnect(&cfg.id.clone(), cx);
        self.modal = Modal::None;
        self.connect(&cfg.id, cx);
        cx.notify();
    }

    fn delete_connection(&mut self, id: &str, cx: &mut Context<Self>) {
        self.disconnect(id, cx);
        let _ = self.store.delete_connection(id);
        self.connections.retain(|c| c.id != id);
        for t in &mut self.tabs {
            if t.conn.as_deref() == Some(id) {
                t.conn = None;
            }
        }
        cx.notify();
    }
}

// ---------- 渲染 ----------
fn label_text(cx: &App) -> Hsla {
    cx.theme().muted_foreground
}

impl Shell {
    fn render_sidebar(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows();
        let n = rows.len();
        let theme = cx.theme().clone();
        let empty = self.connections.is_empty();
        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .window_control_area(WindowControlArea::Drag)
                    .h(px(38.))
                    .flex_shrink_0()
                    // macOS：左侧留出红绿灯的位置（14px 起、约 52px 宽）
                    .pl(px(if cfg!(target_os = "macos") { 78. } else { 12. }))
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .child(h_flex().flex_1().gap_1p5().items_baseline().child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child(self.t("sidebar.connections"))).child(div().text_xs().font_family(crate::theme::MONO).text_color(theme.muted_foreground.opacity(0.7)).child(self.connections.len().to_string())))
                    .child(Button::new("new-conn").icon(IconName::Plus).ghost().small().tooltip(self.t("sidebar.new")).on_click(cx.listener(|this, _, w, cx| this.open_conn_form(None, w, cx)))),
            )
            .child(div().px_3().pb_2().child(Input::new(&self.search).prefix(Icon::new(IconName::Search).small()).cleanable(true)))
            .child(if empty {
                v_flex()
                    .flex_1()
                    .px_4()
                    .pt_6()
                    .gap_1()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(self.t("sidebar.empty")))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("sidebar.empty_hint")))
                    .into_any_element()
            } else {
                uniform_list(
                    "tree",
                    n,
                    cx.processor(move |this, range: std::ops::Range<usize>, window, cx| range.map(|i| this.render_row(i, &rows[i], window, cx)).collect::<Vec<_>>()),
                )
                .flex_1()
                .px_1()
                .into_any_element()
            })
    }

    fn render_row(&mut self, i: usize, r: &TreeRow, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let row = r.clone();
        let group = SharedString::from(format!("row-{i}"));
        let connecting = matches!(r.state, Some(ConnState::Connecting));
        let failed = matches!(r.state, Some(ConnState::Failed(_)));
        let is_table = !r.is_conn && matches!(r.icon, IconName::Table | IconName::Eye);
        // 当前标签绑定的连接：行底淡琥珀 + 左侧琥珀竖线，一眼看出"我在操作哪个库"
        let is_active_conn = r.is_conn && self.tabs.get(self.active).and_then(|t| t.conn.as_deref()) == Some(r.conn.as_str());
        if r.is_group {
            // 分组标题：小号灰字 + 计数，不再和连接行同一视觉重量
            return h_flex()
                .id(("tree-row", i))
                .w_full()
                .h(px(30.))
                .mx_1()
                .mt_1()
                .px_2()
                .gap_1p5()
                .items_end()
                .pb_1()
                .cursor_pointer()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .hover(|s| s.text_color(theme.foreground))
                .child(Icon::new(if r.expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size_3())
                .child(div().flex_1().truncate().child(r.label.clone()))
                .child(div().font_family(crate::theme::MONO).font_weight(FontWeight::NORMAL).text_color(theme.muted_foreground.opacity(0.7)).child(r.detail.clone()))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_node(&row, cx)))
                .into_any_element();
        }
        h_flex()
            .id(("tree-row", i))
            .relative()
            .debug_selector(move || format!("sidebar-row-{i}"))
            .w_full()
            .group(group.clone())
            .h(px(if r.is_conn { 32. } else { 28. }))
            .mx_1()
            .pl(px(8. + r.depth as f32 * 14.))
            .pr_1()
            .gap_1p5()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .border_l_2()
            .border_color(if is_active_conn { theme.primary } else { gpui_kit::transparent_black() })
            .when(is_active_conn, |d| d.bg(theme.list_active))
            .hover(|s| s.bg(theme.sidebar_accent))
            .child(div().w(px(12.)).flex_shrink_0().when(r.expandable, |d| d.child(Icon::new(if r.expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size_3().text_color(theme.muted_foreground))))
            .child(if r.is_conn {
                div().size(px(8.)).rounded_full().flex_shrink_0().bg(if failed { theme.danger } else if matches!(r.state, Some(ConnState::Ready)) { Hsla::from(rgb(r.color)) } else { theme.muted_foreground.opacity(0.4) }).into_any_element()
            } else {
                Icon::new(r.icon).size_3p5().text_color(if r.pk { theme.warning } else { theme.muted_foreground }).into_any_element()
            })
            .child(div().id(("sidebar-name", i)).debug_selector(move || format!("sidebar-name-{i}")).flex_1().min_w_0().truncate().text_sm().when(r.is_conn, |d| d.font_weight(FontWeight::MEDIUM)).child(r.label.clone()))
            .when(!r.is_conn && !r.detail.is_empty(), |d| d.child(div().text_xs().text_color(theme.muted_foreground).child(r.detail.clone())))
            .when(r.is_conn && !r.detail.is_empty(), |d| d.child(div().px_1().h(px(16.)).flex_shrink_0().flex().items_center().rounded(px(3.)).bg(theme.muted_foreground.opacity(0.12)).text_color(theme.muted_foreground).text_size(px(10.)).font_family(crate::theme::MONO).child(r.detail.clone())))
            .when(connecting, |d| d.child(Icon::new(IconName::LoaderCircle).size_3p5().text_color(theme.muted_foreground)))
            .when(is_table && !r.is_conn, |d| {
                let (conn, table) = (r.conn.clone(), r.label.clone());
                let schema = r.path.first().cloned().unwrap_or_default();
                d.child(
                    h_flex()
                        .absolute()
                        .right_1()
                        .top_0()
                        .h_full()
                        .items_center()
                        .gap_0p5()
                        .rounded_md()
                        .bg(theme.sidebar_accent) // 与行悬停色一致，盖住名称末尾，避免文字穿过按钮
                        .invisible()
                        .group_hover(group.clone(), |s| s.visible())
                        .child(Button::new(("design", i)).icon(IconName::Settings2).ghost().xsmall().tooltip(tr(self.lang, "tree.design")).on_click(cx.listener({
                            let (conn, table, schema) = (conn.clone(), table.clone(), schema.clone());
                            move |this, _, _, cx| {
                                this.request_defs(&conn, schema.clone(), DefsPurpose::Design { conn: conn.clone(), table: table.clone() });
                                cx.notify();
                            }
                        })))
                        .child(Button::new(("datacmp", i)).icon(IconName::GitCompareArrows).ghost().xsmall().tooltip(tr(self.lang, "tree.datacmp")).on_click(cx.listener({
                            let (conn, table, schema) = (conn.clone(), table.clone(), schema.clone());
                            move |this, _, window, cx| this.open_datacmp(&conn, &schema, &table, window, cx)
                        })))
                        .child(Button::new(("profile", i)).icon(IconName::ChartPie).ghost().xsmall().tooltip(tr(self.lang, "tree.profile")).on_click(cx.listener({
                            let (conn, table, schema) = (conn.clone(), table.clone(), schema.clone());
                            move |this, _, _, cx| {
                                this.request_defs(&conn, schema.clone(), DefsPurpose::Profile { conn: conn.clone(), table: table.clone() });
                                cx.notify();
                            }
                        })))
                        .child(Button::new(("datagen", i)).icon(IconName::Table2).ghost().xsmall().tooltip(tr(self.lang, "tree.datagen")).on_click(cx.listener({
                            let (conn, table, schema) = (conn.clone(), table.clone(), schema.clone());
                            move |this, _, _, cx| {
                                this.request_defs(&conn, schema.clone(), DefsPurpose::Datagen { conn: conn.clone(), table: table.clone() });
                                cx.notify();
                            }
                        })))
                        .child(Button::new(("ddl", i)).icon(IconName::FileCode).ghost().xsmall().tooltip(tr(self.lang, "tree.ddl")).on_click(cx.listener(move |this, _, _, cx| {
                            this.request_defs(&conn, schema.clone(), DefsPurpose::Ddl { conn: conn.clone(), table: table.clone() });
                            cx.notify();
                        }))),
                )
            })
            .when(r.is_conn, |d| {
                let id = r.conn.clone();
                let (id2, id3) = (id.clone(), id.clone());
                d.child(
                    h_flex()
                        .id(("sidebar-actions", i))
                        .debug_selector(move || format!("sidebar-actions-{i}"))
                        .absolute()
                        .right(px(52.))
                        .top_0()
                        .h_full()
                        .items_center()
                        .gap_0p5()
                        .rounded_md()
                        .bg(theme.sidebar_accent)
                        .invisible()
                        .group_hover(group.clone(), |s| s.visible())
                        .child(Button::new(("edit", i)).icon(IconName::Pencil).ghost().xsmall().on_click(cx.listener(move |this, _, w, cx| this.open_conn_form(Some(id.clone()), w, cx))))
                        .child(Button::new(("disc", i)).icon(IconName::Unplug).ghost().xsmall().on_click(cx.listener(move |this, _, _, cx| this.disconnect(&id2, cx))))
                        .child(Button::new(("del", i)).icon(IconName::Trash).ghost().xsmall().on_click(cx.listener(move |this, _, _, cx| this.delete_connection(&id3, cx)))),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if is_table {
                    this.open_table(&row, window, cx);
                } else {
                    this.toggle_node(&row, cx);
                }
            }))
            .into_any_element()
    }

    fn render_tabs(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .id("tab-bar")
            .overflow_x_scroll()
            .h(px(38.))
            .px_2()
            .gap_1()
            .items_end()
            .flex_shrink_0()
            .bg(theme.sidebar)
            .children(self.tabs.iter().enumerate().map(|(i, t)| {
                let active = i == self.active;
                let color = t.conn.as_ref().and_then(|c| self.connections.iter().find(|x| x.id == *c)).map(|c| c.color);
                let group = SharedString::from(format!("tabg-{i}"));
                let title = if t.title.chars().all(|c| c.is_ascii_digit()) { format!("{} {}", self.t("editor.new_tab"), t.title) } else { t.title.clone() };
                h_flex()
                    .items_end()
                    .flex_shrink_0()
                    .child(
                        h_flex()
                            .id(("tab", i))
                            .group(group.clone())
                            .flex_shrink_0()
                            .h(px(34.))
                            .pl_3()
                            .pr_1()
                            .gap_2()
                            .items_center()
                            .rounded_t(px(6.))
                            .cursor_pointer()
                            .text_sm()
                            .border_t_2()
                            .border_color(gpui_kit::transparent_black())
                            .when(active, |d| d.bg(theme.background).border_color(theme.primary).text_color(theme.foreground).font_weight(FontWeight::MEDIUM))
                            .when(!active, |d| d.text_color(theme.muted_foreground).hover(|s| s.bg(theme.sidebar_accent).text_color(theme.foreground)))
                            .child(div().size(px(6.)).rounded_full().bg(color.map(|c| Hsla::from(rgb(c))).unwrap_or(theme.muted_foreground.opacity(0.3))))
                            .child(title)
                            .when(t.running, |d| d.child(Icon::new(IconName::LoaderCircle).size_3p5()))
                            .child(div().when(!active, |d| d.invisible().group_hover(group.clone(), |s| s.visible())).child(Button::new(("tabx", i)).icon(IconName::X).ghost().xsmall().on_click(cx.listener(move |this, _, w, cx| this.close_tab(i, w, cx)))))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.active = i;
                                cx.notify();
                            }))
                            .context_menu({
                                let this = cx.entity().downgrade();
                                let (l_close, l_others, l_right, l_dup) = (self.t("tab.close"), self.t("tab.close_others"), self.t("tab.close_right"), self.t("tab.duplicate"));
                                move |menu, _, _| {
                                    use sqlkit::tabs::CloseMode;
                                    let item = |label: &'static str, f: fn(&mut Shell, usize, &mut Window, &mut Context<Shell>)| {
                                        let this = this.clone();
                                        PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                            let _ = this.update(cx, |s, cx| f(s, i, window, cx));
                                        })
                                    };
                                    menu.item(item(l_close, |s, i, w, cx| s.close_tabs(CloseMode::This, i, w, cx)))
                                        .item(item(l_others, |s, i, w, cx| s.close_tabs(CloseMode::Others, i, w, cx)))
                                        .item(item(l_right, |s, i, w, cx| s.close_tabs(CloseMode::Right, i, w, cx)))
                                        .separator()
                                        .item(item(l_dup, |s, i, w, cx| s.duplicate_tab(i, w, cx)))
                                }
                            }),
                    )
                    // 相邻两个未选中的标签之间的细分隔线
                    .child(div().w(px(1.)).h(px(14.)).mb(px(10.)).bg(if active || i + 1 == self.active { gpui_kit::transparent_black() } else { theme.border }))
            }))
            .child(Button::new("add-tab").icon(IconName::Plus).ghost().small().mb_0p5().on_click(cx.listener(|this, _, w, cx| {
                let conn = this.tabs.get(this.active).and_then(|t| t.conn.clone());
                this.new_tab(conn, "", w, cx)
            })))
            .child(div().flex_1().h_full().min_w(px(48.)).window_control_area(WindowControlArea::Drag))
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let running = self.tabs.get(self.active).is_some_and(|t| t.running);
        let cancelling = self.tabs.get(self.active).is_some_and(|t| t.cancel_pending);
        let active_conn = self.tabs.get(self.active).and_then(|t| t.conn.clone());
        let chips: Vec<_> = self
            .connections
            .iter()
            .filter(|c| self.sessions.get(&c.id).is_some_and(|s| s.state == ConnState::Ready))
            .map(|c| (c.id.clone(), c.name.clone(), c.color, c.access))
            .collect();
        h_flex()
            .h(px(44.))
            .px_3()
            .gap_2()
            .items_center()
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border)
            .child(if running {
                Button::new("stop").danger().small().icon(IconName::Square).disabled(cancelling).label(self.t(if cancelling { "status.cancelling" } else { "editor.stop" })).on_click(cx.listener(|this, _, _, cx| {
                    this.stop(this.active);
                    cx.notify();
                }))
            } else {
                Button::new("run").primary().small().icon(IconName::Play).label(self.t("editor.run")).on_click(cx.listener(|this, _, _, cx| this.run(false, false, cx)))
            })
            .child(Button::new("run-all").outline().small().icon(IconName::ListVideo).tooltip(self.t("editor.run_selection")).on_click(cx.listener(|this, _, _, cx| this.run(true, false, cx))))
            .child(div().w(px(1.)).h(px(18.)).bg(theme.border))
            .child(h_flex().id("toolbar-chips").flex_1().min_w_0().gap_2().items_center().overflow_x_scroll().children(chips.into_iter().map(|(id, name, color, access)| {
                let on = active_conn.as_deref() == Some(id.as_str());
                let id2 = id.clone();
                h_flex()
                    .id(SharedString::from(format!("chip-{id}")))
                    .h(px(26.))
                    .px_2()
                    .gap_1p5()
                    .items_center()
                    .rounded_full()
                    .cursor_pointer()
                    .text_xs()
                    .border_1()
                    .border_color(if on { Hsla::from(rgb(color)).opacity(0.7) } else { gpui_kit::transparent_black() })
                    .when(on, |d| d.bg(Hsla::from(rgb(color)).opacity(0.14)).text_color(theme.foreground).font_weight(FontWeight::MEDIUM))
                    .when(!on, |d| d.text_color(theme.muted_foreground).hover(|s| s.bg(theme.sidebar_accent).text_color(theme.foreground)))
                    .child(div().size(px(6.)).rounded_full().bg(Hsla::from(rgb(color))))
                    .child(name)
                    .when(access == AccessMode::ReadOnly, |d| d.child(Icon::new(IconName::Lock).size_3()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(t) = this.tabs.get_mut(this.active) {
                            t.conn = Some(id2.clone());
                        }
                        this.refresh_catalogs();
                        cx.notify();
                    }))
            })))
            .child(Button::new("format").ghost().small().icon(IconName::WandSparkles).tooltip(self.t("editor.format")).on_click(cx.listener(|this, _, w, cx| this.format_editor(w, cx))))
            .child(Button::new("detail-toggle").ghost().small().icon(IconName::PanelRight).tooltip(self.t("detail.toggle")).on_click(cx.listener(|this, _, _, cx| {
                this.detail_open = !this.detail_open;
                cx.notify();
            })))
            .child(Button::new("history").ghost().small().icon(IconName::RotateCcwClock).tooltip(self.t("history.title")).on_click(cx.listener(|this, _, w, cx| this.open_history(w, cx))))
            .child(Button::new("palette").ghost().small().icon(IconName::Command).tooltip("Cmd+K").on_click(cx.listener(|this, _, w, cx| this.open_palette(w, cx))))
            .child(Button::new("settings").ghost().small().icon(IconName::Settings).tooltip(self.t("settings.title")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::Settings;
                cx.notify();
            })))
    }

    /// 没有任何连接时的欢迎页：几个直接可点的起步入口，替代"空编辑器 + 小字提示"。
    fn render_welcome(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let cards: [(IconName, &'static str, PItem, bool); 4] = [
            (IconName::Plus, "sidebar.new", PItem::NewConn, true),
            (IconName::Import, "import.dbx", PItem::ImportDbx, false),
            (IconName::Import, "import.dbeaver", PItem::ImportDbeaver, false),
            (IconName::FileSearch, "duck.open", PItem::DuckFile, false),
        ];
        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap_6()
            .child(
                v_flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(56.)).flex().items_center().justify_center().rounded(px(14.)).bg(theme.list_active).border_1().border_color(theme.primary.opacity(0.35)).child(Icon::new(IconName::Database).size(px(28.)).text_color(theme.primary)))
                    .child(div().pt_2().text_2xl().font_weight(FontWeight::SEMIBOLD).text_color(theme.foreground).child(self.t("welcome.title")))
                    .child(div().text_sm().text_color(theme.muted_foreground).child(self.t("welcome.subtitle"))),
            )
            .child(v_flex().w(px(420.)).gap_2().children(cards.into_iter().enumerate().map(|(i, (icon, key, item, primary))| {
                h_flex()
                    .id(("welcome-card", i))
                    .h(px(44.))
                    .px_3()
                    .gap_3()
                    .items_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .when(primary, |d| d.bg(theme.primary).text_color(theme.primary_foreground).hover(|s| s.bg(theme.primary.opacity(0.9))))
                    .when(!primary, |d| d.border_1().border_color(theme.border).bg(theme.muted).text_color(theme.foreground).hover(|s| s.bg(theme.accent).border_color(theme.primary.opacity(0.5))))
                    .child(Icon::new(icon).size_4())
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(self.t(key)))
                    .on_click(cx.listener(move |this, _, w, cx| this.run_pitem(item.clone(), w, cx)))
            })))
            .child(
                v_flex()
                    .items_center()
                    .gap_1()
                    .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("welcome.hint")))
                    .child(h_flex().gap_1p5().items_center().text_xs().text_color(theme.muted_foreground).child(div().px_1p5().h(px(20.)).flex().items_center().rounded(px(4.)).border_1().border_color(theme.border).font_family(crate::theme::MONO).text_color(theme.primary).child("⌘K")).child(self.t("palette.placeholder"))),
            )
            .into_any_element()
    }

    fn render_main(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.connections.is_empty() {
            return v_flex().flex_1().min_w_0().h_full().child(self.render_tabs(cx)).child(self.render_welcome(cx)).into_any_element();
        }
        let theme = cx.theme().clone();
        let tab = self.tabs.get(self.active);
        let (editor, table, err, running) = match tab {
            Some(t) => (Some(t.editor.clone()), Some(t.table.clone()), t.error.clone(), t.running),
            None => (None, None, None, false),
        };
        let _ = running;
        let bar = self.render_filter_bar(cx);
        let find_bar = self.render_find_bar(cx);
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.render_tabs(cx))
            .child(self.render_toolbar(cx))
            .child(
                v_resizable("split")
                    .child(resizable_panel().size(px(240.)).size_range(px(120.)..px(900.)).child(match editor {
                        Some(e) => Editor::new(&e).bordered(false).p_0().h_full().font_family(theme.mono_font_family.clone()).text_size(theme.mono_font_size).into_any_element(),
                        None => div().into_any_element(),
                    }))
                    .child(resizable_panel().child(v_flex().size_full().children(bar).children(find_bar).child(div().flex_1().min_h_0().child(match (table, err) {
                        (_, Some(e)) => v_flex()
                            .size_full()
                            .p_4()
                            .gap_2()
                            .child(h_flex().gap_2().items_center().text_color(theme.danger).child(Icon::new(IconName::CircleAlert).size_4()).child(div().font_weight(FontWeight::SEMIBOLD).child(self.t("error.title"))))
                            .child(div().font_family(theme.mono_font_family.clone()).text_sm().text_color(theme.danger).child(self.loc(&e)))
                            .into_any_element(),
                        (Some(t), None) if t.read(cx).delegate().columns.is_empty() && !running => {
                            let rows: [(&str, &str); 4] = [("⌘↵", self.t("editor.run")), ("⌘⇧↵", self.t("editor.run_all")), ("⌘.", self.t("editor.stop")), ("⌘K", self.t("palette.placeholder"))];
                            v_flex()
                                .size_full()
                                .px_6()
                                .py_5()
                                .gap_1()
                                .child(div().pb_2().text_xs().text_color(theme.muted_foreground).child(self.t("result.empty")))
                                .children(rows.into_iter().map(|(k, l)| {
                                    h_flex()
                                        .gap_3()
                                        .h(px(26.))
                                        .items_center()
                                        .child(h_flex().w(px(76.)).child(div().px_1p5().h(px(22.)).flex().items_center().rounded(px(4.)).border_1().border_color(theme.border).bg(theme.muted).font_family(crate::theme::MONO).text_xs().font_weight(FontWeight::MEDIUM).text_color(theme.primary).child(k)))
                                        .child(div().text_sm().text_color(theme.muted_foreground).child(l))
                                }))
                                .into_any_element()
                        }
                        (Some(t), None) => DataTable::new(&t).stripe(true).bordered(false).into_any_element(),
                        _ => div().into_any_element(),
                    })))),
            )
            .into_any_element()
    }

    fn render_filter_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ix = self.active;
        let t = self.tabs.get(ix)?;
        t.base_sql.as_ref()?;
        let theme = cx.theme().clone();
        let order = t.order.first().cloned();
        let filter = t.filter.clone();
        Some(
            h_flex()
                .h(px(36.))
                .px_3()
                .gap_2()
                .items_center()
                .flex_shrink_0()
                .child(Icon::new(IconName::ListFilter).size_4().text_color(theme.muted_foreground))
                .child(div().flex_1().child(Input::new(&filter).appearance(false)))
                .when_some(order, |d, (col, desc)| {
                    d.child(
                        h_flex()
                            .gap_1()
                            .px_2()
                            .h(px(22.))
                            .items_center()
                            .rounded_full()
                            .bg(theme.accent)
                            .text_xs()
                            .font_family(crate::theme::MONO)
                            .child(Icon::new(if desc { IconName::ArrowDown } else { IconName::ArrowUp }).size_3())
                            .child(col),
                    )
                })
                .when(self.selected_session(ix, cx).is_some(), |d| d.child(Button::new("kill-session").ghost().xsmall().icon(IconName::Ban).label(self.t("proc.kill")).on_click(cx.listener(|this, _, _, cx| this.open_kill(cx)))))
                .child(Button::new("find-open").ghost().xsmall().icon(IconName::Search).tooltip(self.t("find.title")).on_click(cx.listener(|this, _, w, cx| this.open_find(w, cx))))
                .child({
                    let (shown, total) = {
                        let d = self.tabs[ix].table.read(cx).delegate();
                        (d.shown.len(), d.columns.len())
                    };
                    let tab_id = self.tabs[ix].id;
                    let b = Button::new("col-mgr").ghost().xsmall().icon(IconName::Columns3).tooltip(self.t("grid.columns"));
                    let b = if shown != total || self.tabs[ix].table.read(cx).delegate().layout.is_default() == false { b.label(format!("{shown}/{total}")) } else { b };
                    b.on_click(cx.listener(move |this, _, _, cx| {
                        this.modal = Modal::Columns { tab: tab_id };
                        cx.notify();
                    }))
                })
                .child(Button::new("clear-filter").ghost().xsmall().icon(IconName::Eraser).tooltip(self.t("grid.filter_clear")).on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(t) = this.tabs.get_mut(ix) {
                        t.order.clear();
                    }
                    this.clear_filter(ix, cx);
                })))
                .into_any_element(),
        )
    }

    fn render_status(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let tab = self.tabs.get(self.active);
        let text: String = match tab {
            Some(t) if t.running && t.cancel_error.is_some() => trf(self.lang, "status.cancel_failed", &[t.cancel_error.as_deref().unwrap_or_default()]),
            Some(t) if t.running && t.cancel_pending => self.t("status.cancelling").to_string(),
            Some(t) if t.running && t.started.is_none() => self.t("status.queued").to_string(),
            Some(t) if t.running => {
                // 已读取的行数随流式到达实时增长；还没有行时只显示时长
                let rows = t.table.read(cx).delegate().buffer.len();
                let secs = i18n::fmt_elapsed(t.started.map(|s| s.elapsed().as_secs()).unwrap_or(0));
                if rows > 0 { trf(self.lang, "status.running_n", &[&i18n::fmt_count(self.lang, rows as u64), &secs]) } else { trf(self.lang, "status.running_t", &[&secs]) }
            }
            Some(t) if t.cancelled => self.t("status.cancelled").to_string(),
            Some(t) if t.error.is_some() => self.t("error.title").to_string(),
            Some(t) => match (t.summary, t.affected) {
                (_, Some(n)) if t.summary.is_some() && t.table.read(cx).delegate().columns.is_empty() => trf(self.lang, "result.affected", &[&n.to_string()]),
                (Some((rows, ms, _)), _) => trf(self.lang, "status.rows", &[&i18n::fmt_count(self.lang, rows as u64), &ms.to_string()]),
                _ => self.t("status.ready").to_string(),
            },
            None => self.t("status.ready").to_string(),
        };
        let truncated = tab.and_then(|t| t.summary).is_some_and(|s| s.2);
        let conn = tab.and_then(|t| t.conn.as_ref()).and_then(|c| self.connections.iter().find(|x| x.id == *c));
        h_flex()
            .h(px(26.))
            .px_3()
            .gap_3()
            .items_center()
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .font_family(crate::theme::MONO)
            .text_color(theme.muted_foreground)
            .child(text)
            .children(self.render_lint_chip(cx))
            .when(truncated, |d| d.child(div().text_color(theme.warning).child(trf(self.lang, "result.truncated", &[&i18n::fmt_count(self.lang, ROW_LIMIT as u64)]))))
            .child(div().flex_1())
            .when_some(self.toast.clone(), |d, t| {
                let t = self.loc(&t); // 带翻译键的错误按当前语言显示
                let id = SharedString::from(format!("toast-{t}"));
                // 错误提示是单行截断的，数据库报错的关键信息（约束名、列名）常在后面：较长的错误可以点开看全文、复制
                let long = !self.toast_ok && (t.chars().count() > 56 || t.contains('\n'));
                let full = t.clone();
                d.child(
                    h_flex()
                        .id("toast")
                        .gap_2()
                        .items_center()
                        .max_w(px(560.))
                        .child(div().min_w_0().truncate().text_color(if self.toast_ok { theme.success } else { theme.danger }).child(t))
                        .when(long, |d| {
                            d.cursor_pointer()
                                .child(div().flex_shrink_0().underline().text_color(theme.muted_foreground).child(self.t("toast.details")))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.modal = Modal::ErrorDetail(full.clone());
                                    this.toast = None;
                                    cx.notify();
                                }))
                        })
                        .with_animation(id, Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()), |d, t| d.opacity(t)),
                )
            })
            .when_some(conn, |d, c| d.child(h_flex().gap_1p5().items_center().child(div().size(px(6.)).rounded_full().bg(Hsla::from(rgb(c.color)))).child(format!("{} · {}", c.engine.label(), c.name))))
    }
}

// ---------- 文件：打开 .sql / 导入 CSV / 导入 DBeaver ----------
impl Shell {
    fn pick_file(&mut self, purpose: FilePurpose, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(p) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| {
                        this.picked = Some((purpose, p));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn import_dbeaver_default(&mut self, cx: &mut Context<Self>) {
        let home = std::env::var("HOME").unwrap_or_default();
        let p = std::path::PathBuf::from(home).join("Library/DBeaverData/workspace6/General/.dbeaver/data-sources.json");
        if p.exists() {
            self.picked = Some((FilePurpose::Dbeaver, p));
            cx.notify();
        } else {
            self.toast = Some(self.t("import.dbeaver_missing").to_string());
            self.toast_ok = false;
            self.pick_file(FilePurpose::Dbeaver, cx);
        }
    }

    fn import_dbx_default(&mut self, cx: &mut Context<Self>) {
        let home = std::env::var("HOME").unwrap_or_default();
        let p = std::path::PathBuf::from(home).join("Library/Application Support/com.dbx.app/dbx.db");
        if p.exists() {
            self.picked = Some((FilePurpose::Dbx, p));
            cx.notify();
        } else {
            self.toast = Some(self.t("import.dbx_missing").to_string());
            self.toast_ok = false;
            self.pick_file(FilePurpose::Dbx, cx);
        }
    }

    /// 把导入的连接存进本地存储并加入列表（同 id 的更新，不重复）；返回提示文字
    fn apply_import(&mut self, r: store::import::ImportResult, cx: &App) -> String {
        let n = r.connections.len();
        let (skipped, need_pw) = (r.skipped.len(), r.needs_password.clone());
        for c in r.connections {
            // 重复导入时保留已经补填过的密码
            let mut c = c;
            if c.password.is_empty() {
                if let Some(old) = self.connections.iter().find(|x| x.id == c.id) {
                    c.password = old.password.clone();
                }
            }
            let _ = self.store.save_connection(&c);
            match self.connections.iter_mut().find(|x| x.id == c.id) {
                Some(slot) => *slot = c,
                None => self.connections.push(c),
            }
        }
        let mut msg = trf(self.lang, "import.dbeaver_done", &[&n.to_string(), &skipped.to_string()]);
        // 会话：标签页、历史、已保存的 SQL（DBeaver 没有这些，三项都为 0 时不提示）
        let hist = self.store.import_history(&r.history).unwrap_or(0);
        let snips = self.store.import_snippets(&r.snippets).unwrap_or(0);
        let open: std::collections::HashSet<(Option<String>, String)> = self.tabs.iter().map(|t| (t.conn.clone(), t.editor.read(cx).value().to_string())).collect();
        let mut tabs = 0;
        for t in r.tabs {
            if open.contains(&(t.conn.clone(), t.sql.clone())) {
                continue; // 已经开着同样内容的标签，重复导入不再多开
            }
            self.pending_tabs.push((t.conn, t.sql, t.title, false));
            tabs += 1;
        }
        if tabs + hist + snips > 0 {
            msg.push_str(" · ");
            msg.push_str(&trf(self.lang, "import.session_done", &[&tabs.to_string(), &hist.to_string(), &snips.to_string()]));
        }
        if !need_pw.is_empty() {
            msg.push_str(" · ");
            msg.push_str(&trf(self.lang, "import.need_password", &[&need_pw.len().to_string(), &need_pw.join("、")]));
        }
        msg
    }

    fn handle_picked(&mut self, purpose: FilePurpose, path: std::path::PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(purpose, FilePurpose::DuckFile) {
            let Some(q) = sqlkit::filequery::file_query(&path.to_string_lossy()) else {
                self.toast = Some(self.t("duck.unsupported").to_string());
                self.toast_ok = false;
                cx.notify();
                return;
            };
            let id = "duckdb-mem";
            if !self.connections.iter().any(|c| c.id == id) {
                let mut c = ConnectionConfig::new(id, "DuckDB (memory)", Engine::DuckDb);
                c.database = ":memory:".into();
                c.color = 0xF5C518;
                let _ = self.store.save_connection(&c);
                self.connections.push(c);
            }
            self.connect(id, cx);
            self.new_tab(Some(id.into()), &q, window, cx);
            if let Some(t) = self.tabs.last_mut() {
                t.title = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            }
            if matches!(self.sessions.get(id).map(|s| &s.state), Some(ConnState::Ready)) {
                self.run(false, true, cx);
            } else {
                self.autorun = Some(id.into());
            }
            cx.notify();
            return;
        }
        if matches!(purpose, FilePurpose::Dbx) {
            match store::import::parse_dbx(&path) {
                Ok(r) => {
                    self.toast = Some(self.apply_import(r, cx));
                    self.toast_ok = true;
                }
                Err(e) => {
                    self.toast = Some(e);
                    self.toast_ok = false;
                }
            }
            cx.notify();
            return;
        }
        // 电子表格是二进制，不能按文本读
        if matches!(purpose, FilePurpose::ImportCsv) && core_db::xlsx_read::is_spreadsheet(&path) {
            let Some(conn) = self.tab_conn(self.active) else {
                self.toast = Some(self.t("import.pick_conn").to_string());
                self.toast_ok = false;
                cx.notify();
                return;
            };
            match core_db::xlsx_read::sheet_names(&path) {
                Ok(sheets) if !sheets.is_empty() => {
                    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "imported".into());
                    let table = self.import_table_input(stem, window, cx);
                    let empty = sqlkit::csvimport::CsvTable { header: vec![], rows: vec![] };
                    self.modal = Modal::ImportCsv(Box::new(CsvImport { conn, table, parsed: empty, types: vec![], create: true, excel: Some(ExcelSrc { path, sheets, cur: 0, error_cells: 0 }) }));
                    self.load_excel_sheet(0, cx);
                }
                Ok(_) => {
                    self.toast = Some(self.t("import.xlsx_none").to_string());
                    self.toast_ok = false;
                }
                Err(e) => {
                    self.toast = Some(format!("{}: {e}", path.display()));
                    self.toast_ok = false;
                }
            }
            cx.notify();
            return;
        }
        // 带 BOM 的 UTF-8 / UTF-16（Excel「Unicode 文本」）也能打开；GBK 等给出看得懂的提示
        let text = match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| sqlkit::textenc::decode(&b)) {
            Ok(t) => t,
            Err(e) => {
                self.toast = Some(format!("{}: {}", path.display(), self.loc(&e)));
                self.toast_ok = false;
                return;
            }
        };
        match purpose {
            FilePurpose::OpenSql => {
                let conn = self.tabs.get(self.active).and_then(|t| t.conn.clone());
                self.new_tab(conn, &text, window, cx);
                if let Some(t) = self.tabs.last_mut() {
                    t.title = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                }
            }
            FilePurpose::Dbeaver => match store::import::parse_dbeaver(&text) {
                Ok(r) => {
                    self.toast = Some(self.apply_import(r, cx));
                    self.toast_ok = true;
                }
                Err(e) => {
                    self.toast = Some(e);
                    self.toast_ok = false;
                }
            },
            FilePurpose::Dbx | FilePurpose::DuckFile => {}
            FilePurpose::ImportCsv => {
                let Some(conn) = self.tab_conn(self.active) else {
                    self.toast = Some(self.t("import.pick_conn").to_string());
                    self.toast_ok = false;
                    return;
                };
                let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                let parsed = if matches!(ext.as_str(), "json" | "jsonl" | "ndjson") {
                    sqlkit::csvimport::parse_json_rows(&text)
                } else {
                    let delim = if ext == "tsv" { '\t' } else { sqlkit::csvimport::detect_delimiter(&text) };
                    sqlkit::csvimport::parse_csv(&text, delim)
                };
                match parsed {
                    Ok(parsed) => {
                        let types = sqlkit::csvimport::infer_types(&parsed);
                        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "imported".into());
                        let table = self.import_table_input(stem, window, cx);
                        self.modal = Modal::ImportCsv(Box::new(CsvImport { conn, table, parsed, types, create: true, excel: None }));
                    }
                    Err(e) => { self.toast = Some(e); self.toast_ok = false; }
                }
            }
        }
        cx.notify();
    }

    /// 导入弹窗里的目标表名输入框：打开就聚焦，回车即导入
    fn import_table_input(&mut self, default: String, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(default));
        cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                this.run_import(cx);
            }
        })
        .detach();
        input.update(cx, |s, cx| s.focus(window, cx));
        input
    }

    /// 读电子表格的第 `ix` 个工作表，更新弹窗里的预览与推断类型。读失败（空表等）时留在原来的选择上并提示原因。
    fn load_excel_sheet(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Modal::ImportCsv(f) = &mut self.modal else { return };
        let Some(src) = &mut f.excel else { return };
        let Some(name) = src.sheets.get(ix).cloned() else { return };
        match core_db::xlsx_read::read_sheet(&src.path, &name) {
            Ok((table, errors)) => {
                f.types = sqlkit::csvimport::infer_types(&table);
                f.parsed = table;
                src.cur = ix;
                src.error_cells = errors;
            }
            Err(e) => {
                let first = f.parsed.header.is_empty();
                self.toast = Some(format!("{name}: {e}"));
                self.toast_ok = false;
                if first {
                    // 第一次打开就读不出来（比如第一个工作表是空的）：关掉弹窗比留一个空预览更清楚
                    self.modal = Modal::None;
                }
            }
        }
        cx.notify();
    }

    fn run_import(&mut self, cx: &mut Context<Self>) {
        let Modal::ImportCsv(f) = &self.modal else { return };
        let Some(cfg) = self.connections.iter().find(|c| c.id == f.conn).cloned() else { return };
        let need = if f.create { Kind::Ddl } else { Kind::Write };
        if !cfg.access.allows(need) {
            self.toast = Some(self.t(if cfg.access == AccessMode::ReadOnly { "blocked.readonly" } else { "blocked.mode" }).to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        }
        let d = cfg.engine.dialect();
        let table = f.table.read(cx).value().to_string();
        let mapping: Vec<(String, usize, sqlkit::csvimport::Inferred)> = f.parsed.header.iter().enumerate().map(|(i, h)| (h.clone(), i, f.types[i])).collect();
        let mut stmts = vec![];
        if f.create {
            stmts.push(sqlkit::csvimport::create_table_sql(d, &table, &f.parsed.header, &f.types));
        }
        stmts.extend(sqlkit::csvimport::build_inserts(d, &table, &mapping, &f.parsed.rows, 500));
        self.import_rows = f.parsed.rows.len();
        self.import_conn = Some(f.conn.clone());
        if let Some(s) = self.sessions.get(&f.conn) {
            let _ = s.worker.tx.send(Cmd::Batch { tab: 0, statements: stmts });
        }
        self.modal = Modal::None;
        cx.notify();
    }

    /// 重新读取该连接下所有已展开的节点（导入/改结构之后刷新树）
    fn refresh_conn(&mut self, conn: &str) {
        let prefix = format!("{conn}\u{1}");
        let mut paths: Vec<Vec<String>> = self.expanded.iter().filter_map(|k| k.strip_prefix(&prefix).map(|r| r.split('\u{1}').map(str::to_string).collect())).collect();
        paths.push(vec![]);
        for p in paths {
            self.request_schema(conn, p);
        }
    }
}

// ---------- 表结构：DDL / ER / Schema 对比 ----------
impl Shell {
    fn default_schema(cfg: &ConnectionConfig) -> String {
        match cfg.engine {
            Engine::Sqlite | Engine::DuckDb => "main".into(),
            Engine::Postgres => "public".into(),
            Engine::Mysql => cfg.database.clone(),
            Engine::ClickHouse => if cfg.database.is_empty() { "default".into() } else { cfg.database.clone() },
            Engine::Redis => "db0".into(),
        }
    }

    fn request_defs(&mut self, conn: &str, schema: String, purpose: DefsPurpose) {
        let token = self.next_token;
        self.next_token += 1;
        if let Some(s) = self.sessions.get(conn) {
            self.defs_wait.insert(token, purpose);
            let _ = s.worker.tx.send(Cmd::TableDefs { token, schema });
        }
    }

    fn dialect_of(&self, conn: &str) -> sqlkit::Dialect {
        self.connections.iter().find(|c| c.id == conn).map(|c| c.engine.dialect()).unwrap_or(sqlkit::Dialect::Postgres)
    }

    fn open_er(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = self.tab_conn(self.active) else {
            self.toast = Some(self.t("import.pick_conn").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        };
        let Some(cfg) = self.connections.iter().find(|c| c.id == conn) else { return };
        let schema = Self::default_schema(cfg);
        self.request_defs(&conn, schema, DefsPurpose::Er { conn: conn.clone() });
        self.toast = Some(self.t("defs.loading").to_string());
        self.toast_ok = true;
        cx.notify();
    }

    fn open_diff(&mut self, cx: &mut Context<Self>) {
        let a = self.tab_conn(self.active);
        self.modal = Modal::Diff(Box::new(DiffState { a, b: None, defs_a: None, defs_b: None, sql: None, busy: false, stmts: vec![], manual: vec![], confirm: false, running: false, error: None }));
        cx.notify();
    }

    fn run_diff(&mut self, cx: &mut Context<Self>) {
        let Modal::Diff(d) = &mut self.modal else { return };
        let (Some(a), Some(b)) = (d.a.clone(), d.b.clone()) else { return };
        d.busy = true;
        d.defs_a = None;
        d.defs_b = None;
        d.sql = None;
        d.stmts.clear();
        d.manual.clear();
        d.confirm = false;
        let (sa, sb) = {
            let f = |id: &str| self.connections.iter().find(|c| c.id == id).map(Self::default_schema).unwrap_or_default();
            (f(&a), f(&b))
        };
        self.request_defs(&a, sa, DefsPurpose::DiffA);
        self.request_defs(&b, sb, DefsPurpose::DiffB);
        cx.notify();
    }

    fn on_defs(&mut self, token: u64, result: Result<Vec<sqlkit::diff::TableDef>, String>, cx: &mut Context<Self>) {
        let Some(purpose) = self.defs_wait.remove(&token) else { return };
        let defs = match result {
            Ok(d) => d,
            Err(e) => {
                self.toast = Some(e);
                self.toast_ok = false;
                if let Modal::Diff(d) = &mut self.modal {
                    d.busy = false;
                }
                cx.notify();
                return;
            }
        };
        match purpose {
            DefsPurpose::Ddl { conn, table } => {
                let d = self.dialect_of(&conn);
                if let Some(t) = defs.iter().find(|t| t.name == table) {
                    self.pending_tabs.push((Some(conn), sqlkit::diff::ddl(d, t), format!("DDL {table}"), false));
                }
            }
            DefsPurpose::Er { conn } => {
                self.toast = None;
                let conn_name = self.connections.iter().find(|c| c.id == conn).map(|c| c.name.clone()).unwrap_or_default();
                self.modal = Modal::Er(Box::new(ErState { conn_name, defs }));
            }
            DefsPurpose::DataCmp { conn, table } => self.datacmp_on_defs(conn, table, defs, cx),
            p @ (DefsPurpose::Profile { .. } | DefsPurpose::Datagen { .. } | DefsPurpose::Dictionary { .. } | DefsPurpose::Design { .. }) => self.tools_on_defs(p, defs, cx),
            DefsPurpose::DiffA | DefsPurpose::DiffB => {
                let target = self.diff_target_dialect();
                if let Modal::Diff(d) = &mut self.modal {
                    if matches!(purpose, DefsPurpose::DiffA) { d.defs_a = Some(defs) } else { d.defs_b = Some(defs) }
                    if let (Some(a), Some(b)) = (&d.defs_a, &d.defs_b) {
                        // A 是参照（源），B 是被修改的（目标）：语句在 B 上执行，用 B 的方言
                        let changes = sqlkit::diff::changes_to_match(b, a);
                        d.sql = Some(if changes.is_empty() { String::new() } else { changes.iter().map(|c| sqlkit::diff::to_sql(target, c)).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n") });
                        (d.stmts, d.manual) = sqlkit::diff::sync_statements(target, &changes);
                        d.busy = false;
                    }
                }
            }
        }
        cx.notify();
    }

    /// 对目标库执行 Schema 对比生成的语句（已二次确认）。访问模式再核对一次，不信任界面状态。
    fn run_sync(&mut self, cx: &mut Context<Self>) {
        let Modal::Diff(d) = &mut self.modal else { return };
        if d.running || d.stmts.is_empty() {
            return;
        }
        let Some(target) = d.b.clone() else { return };
        let Some(cfg) = self.connections.iter().find(|c| c.id == target) else { return };
        if let Some(bad) = d.stmts.iter().find(|s| !cfg.access.allows(classify(&s.sql))) {
            d.error = Some(trf(self.lang, "blocked.with_sql", &[tr(self.lang, if cfg.access == AccessMode::ReadOnly { "blocked.readonly" } else { "blocked.mode" }), bad.sql.lines().next().unwrap_or_default()]));
            d.confirm = false;
            cx.notify();
            return;
        }
        let Some(sess) = self.sessions.get(&target) else { return };
        let statements: Vec<String> = d.stmts.iter().map(|s| s.sql.clone()).collect();
        d.running = true;
        d.error = None;
        let _ = sess.worker.tx.send(Cmd::Script { tab: worker::SCHEMA_SYNC, statements });
        cx.notify();
    }

    fn on_sync_done(&mut self, result: Result<usize, String>, cx: &mut Context<Self>) {
        let target = match &mut self.modal {
            Modal::Diff(d) => {
                d.running = false;
                d.confirm = false;
                d.b.clone()
            }
            _ => None,
        };
        match result {
            Ok(n) => {
                self.toast = Some(trf(self.lang, "diff.synced", &[&n.to_string()]));
                self.toast_ok = true;
                if let Some(t) = target {
                    self.refresh_conn(&t);
                }
                self.run_diff(cx); // 再对比一次：应当显示「两边结构完全一致」
            }
            Err(e) => {
                if let Modal::Diff(d) = &mut self.modal {
                    d.error = Some(e);
                }
                if let Some(t) = target {
                    self.refresh_conn(&t); // MySQL 可能执行了一部分，树要刷新
                }
            }
        }
        cx.notify();
    }

    fn diff_target_dialect(&self) -> sqlkit::Dialect {
        match &self.modal {
            Modal::Diff(d) => d.b.as_deref().map(|b| self.dialect_of(b)).unwrap_or(sqlkit::Dialect::Postgres),
            _ => sqlkit::Dialect::Postgres,
        }
    }

    fn render_er(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Er(er) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let (nodes, edges, (w, h)) = sqlkit::er::layout(&er.defs);
        let empty = er.defs.is_empty();
        let line_color = theme.primary.opacity(0.75);
        let paint_edges: Vec<((f32, f32), (f32, f32), bool)> = edges.iter().map(|e| sqlkit::er::anchors(&nodes, e)).collect();
        let boxes: Vec<AnyElement> = nodes
            .iter()
            .map(|n| {
                let t = &er.defs[n.table];
                v_flex()
                    .absolute()
                    .left(px(n.x))
                    .top(px(n.y))
                    .w(px(n.w))
                    .h(px(n.h))
                    .rounded(px(6.))
                    .bg(theme.popover)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .child(h_flex().h(px(sqlkit::er::HEADER_H)).px_3().items_center().bg(theme.accent).font_weight(FontWeight::SEMIBOLD).text_sm().child(t.name.clone()))
                    .children(t.columns.iter().take(n.rows).map(|c| {
                        h_flex()
                            .h(px(sqlkit::er::ROW_H))
                            .px_3()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .child(div().w(px(12.)).when(c.pk, |d| d.child(Icon::new(IconName::Key).size_3().text_color(theme.primary))))
                            .child(div().flex_1().truncate().child(c.name.clone()))
                            .child(div().font_family(crate::theme::MONO).text_color(theme.muted_foreground.opacity(0.8)).child(c.type_name.clone()))
                    }))
                    .when(n.hidden > 0, |d| d.child(h_flex().h(px(sqlkit::er::ROW_H)).px_3().items_center().text_xs().text_color(theme.muted_foreground).child(trf(self.lang, "er.more", &[&n.hidden.to_string()]))))
                    .into_any_element()
            })
            .collect();
        let canvas_el = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                for ((x1, y1), (x2, y2), right) in paint_edges {
                    let o = bounds.origin;
                    let p = |x: f32, y: f32| point(o.x + px(x), o.y + px(y));
                    let off = if right { 22.0 } else { -22.0 };
                    let end_off = if x1 < x2 || (x1 == x2) { -off } else { -off };
                    let mut b = gpui_kit::PathBuilder::stroke(px(1.5));
                    b.move_to(p(x1, y1));
                    b.line_to(p(x1 + off, y1));
                    if x1 == x2 {
                        b.line_to(p(x1 + off, y2));
                    } else {
                        b.line_to(p(x2 + end_off, y2));
                    }
                    b.line_to(p(x2, y2));
                    if let Ok(path) = b.build() {
                        window.paint_path(path, line_color);
                    }
                }
            },
        )
        .absolute()
        .size_full();
        let title = format!("{} · {}", self.t("er.title"), er.conn_name);
        let body = v_flex()
            .child(h_flex().h(px(48.)).px_5().items_center().border_b_1().border_color(theme.border).child(div().flex_1().text_lg().font_weight(FontWeight::SEMIBOLD).child(title)).child(Button::new("er-close").ghost().small().icon(IconName::X).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            }))))
            .child(div().id("er-scroll").h(px(620.)).overflow_scroll().bg(theme.background).child(div().relative().w(px(w)).h(px(h)).child(canvas_el).children(boxes)))
            .when(empty, |d| d.child(div().p_6().text_sm().text_color(theme.muted_foreground).child(self.t("er.empty"))));
        Some(self.overlay(cx, 1180., body).into_any_element())
    }

    fn render_diff(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Diff(d) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let ready: Vec<(String, String, u32)> = self.connections.iter().filter(|c| self.sessions.get(&c.id).is_some_and(|s| s.state == ConnState::Ready)).map(|c| (c.id.clone(), c.name.clone(), c.color)).collect();
        let (a, b, busy, sql) = (d.a.clone(), d.b.clone(), d.busy, d.sql.clone());
        let (confirm, running, error) = (d.confirm, d.running, d.error.clone());
        let (n_stmts, n_destructive, manual) = (d.stmts.len(), d.stmts.iter().filter(|s| s.destructive).count(), d.manual.clone());
        let target_cfg = b.as_deref().and_then(|id| self.connections.iter().find(|c| c.id == id)).cloned();
        let target_ready = b.as_deref().is_some_and(|id| self.sessions.get(id).is_some_and(|s| s.state == ConnState::Ready));
        // 访问模式拦截：只读不能改结构，读写拦 DROP（要「完全」模式）
        let blocked: Option<&'static str> = target_cfg.as_ref().and_then(|c| {
            d.stmts.iter().find(|s| !c.access.allows(classify(&s.sql))).map(|_| if c.access == AccessMode::ReadOnly { "blocked.readonly" } else { "blocked.mode" })
        });
        let atomic = target_cfg.as_ref().is_some_and(|c| worker::script_atomic(c.engine));
        let target_name = target_cfg.as_ref().map(|c| c.name.clone()).unwrap_or_default();
        let chips = |which: u8, cur: Option<String>, cx: &mut Context<Self>| {
            h_flex().gap_1().flex_wrap().children(ready.iter().enumerate().map(|(i, (id, name, color))| {
                let on = cur.as_deref() == Some(id.as_str());
                let id2 = id.clone();
                h_flex()
                    .id(SharedString::from(format!("diff-chip-{which}-{i}")))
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
                        if let Modal::Diff(d) = &mut this.modal {
                            if which == 0 { d.a = Some(id2.clone()) } else { d.b = Some(id2.clone()) }
                            d.sql = None;
                        }
                        cx.notify();
                    }))
            }))
        };
        let (ca, cb) = (chips(0, a.clone(), cx), chips(1, b.clone(), cx));
        let can_run = a.is_some() && b.is_some() && !busy;
        let sql_open = sql.clone().unwrap_or_default();
        let sql_copy = sql_open.clone();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("diff.title")))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("diff.hint")))
            .child(v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("diff.source"))).child(ca))
            .child(v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("diff.target"))).child(cb))
            .when_some(sql.clone(), |d, s| {
                d.child(if s.is_empty() {
                    div().p_3().text_sm().text_color(theme.success).child(self.t("diff.same")).into_any_element()
                } else {
                    div().id("diff-sql").max_h(px(300.)).overflow_y_scroll().p_3().rounded(px(5.)).bg(theme.background).border_1().border_color(theme.border).font_family(crate::theme::MONO).text_xs().child(s).into_any_element()
                })
            })
            .when_some(error.clone(), |d, e| d.child(h_flex().gap_2().items_start().text_color(theme.danger).child(Icon::new(IconName::CircleX).size_4()).child(div().flex_1().min_w_0().text_sm().child(self.loc(&e)))))
            .when(confirm && n_stmts > 0, |d| {
                d.child(
                    v_flex()
                        .gap_1p5()
                        .p_3()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(if n_destructive > 0 { theme.danger } else { theme.warning })
                        .child(h_flex().gap_2().items_center().text_color(if n_destructive > 0 { theme.danger } else { theme.warning }).child(Icon::new(IconName::TriangleAlert).size_4()).child(div().font_weight(FontWeight::SEMIBOLD).child(self.t("diff.exec_title"))))
                        .child(div().text_sm().child(trf(self.lang, "diff.exec_summary", &[&target_name, &n_stmts.to_string()])))
                        .when(n_destructive > 0, |d| d.child(div().text_sm().text_color(theme.danger).child(trf(self.lang, "diff.exec_destructive", &[&n_destructive.to_string()]))))
                        .when(!manual.is_empty(), |d| d.child(div().text_xs().text_color(theme.muted_foreground).child(trf(self.lang, "diff.exec_manual", &[&manual.len().to_string()]))))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(self.t(if atomic { "diff.exec_atomic" } else { "diff.exec_nonatomic" }))),
                )
            })
            .when_some(blocked.filter(|_| n_stmts > 0), |d, k| d.child(div().text_xs().text_color(theme.warning).child(self.t(k))))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .when(!sql_copy.is_empty() && !confirm, |d| {
                        let (c1, c2) = (sql_copy.clone(), sql_open.clone());
                        d.child(Button::new("diff-copy").outline().small().icon(IconName::Copy).label(self.t("diff.copy")).on_click(cx.listener(move |this, _, _, cx| this.copy_text(c1.clone(), cx))))
                            .child(Button::new("diff-open").outline().small().icon(IconName::FileCode).label(self.t("diff.open")).on_click(cx.listener(move |this, _, _, cx| {
                                // 语句是给目标库（B）的，不能开在当前活动标签上（那个标签连的不一定是目标）
                                let conn = match &this.modal {
                                    Modal::Diff(d) => d.b.clone(),
                                    _ => None,
                                };
                                let title = this.t("diff.title").to_string();
                                this.pending_tabs.push((conn, c2.clone(), title, false));
                                this.modal = Modal::None;
                                cx.notify();
                            })))
                    })
                    .when(!confirm && n_stmts > 0, |d| {
                        d.child(Button::new("diff-exec").outline().small().icon(IconName::Play).label(self.t("diff.exec")).disabled(!target_ready || blocked.is_some() || running).on_click(cx.listener(|this, _, _, cx| {
                            if let Modal::Diff(d) = &mut this.modal {
                                d.confirm = true;
                                d.error = None;
                            }
                            cx.notify();
                        })))
                    })
                    .child(Button::new("diff-close").ghost().small().label(self.t(if confirm { "diff.exec_back" } else { "conn.cancel" })).on_click(cx.listener(move |this, _, _, cx| {
                        if confirm {
                            if let Modal::Diff(d) = &mut this.modal {
                                d.confirm = false;
                            }
                        } else {
                            this.modal = Modal::None;
                        }
                        cx.notify();
                    })))
                    .when(confirm, |d| {
                        d.child(Button::new("diff-go").danger().small().label(self.t(if running { "diff.running" } else { "diff.exec_go" })).disabled(running).on_click(cx.listener(|this, _, _, cx| this.run_sync(cx))))
                    })
                    .when(!confirm, |d| {
                        d.child({
                            let b = Button::new("diff-run").primary().small().label(self.t("diff.run"));
                            b.disabled(!can_run).on_click(cx.listener(|this, _, _, cx| this.run_diff(cx)))
                        })
                    }),
            );
        Some(self.overlay(cx, 680., body).into_any_element())
    }
}

// ---------- AI 生成 SQL ----------
impl Shell {
    fn open_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let l = self.lang;
        let conn = self.tab_conn(self.active);
        let prompt = cx.new(|cx| InputState::new(window, cx).placeholder(tr(l, "ai.prompt")));
        let endpoint = cx.new(|cx| InputState::new(window, cx).default_value(self.store.setting("ai_endpoint").unwrap_or_else(|| "https://api.openai.com/v1".into())));
        let model = cx.new(|cx| InputState::new(window, cx).default_value(self.store.setting("ai_model").unwrap_or_else(|| "gpt-4o-mini".into())));
        let key = cx.new(|cx| InputState::new(window, cx).masked(true).default_value(self.store.secret("ai-api-key")));
        cx.subscribe_in(&prompt, window, |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                this.run_ai(cx);
            }
        })
        .detach();
        let h = prompt.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| h.focus(window, cx));
        let show_cfg = self.store.secret("ai-api-key").is_empty() && self.store.setting("ai_endpoint").is_none();
        self.modal = Modal::Ai(Box::new(AiState { conn, prompt, endpoint, model, key, show_cfg, busy: false, error: conn_missing(&self.tab_conn(self.active), l) }));
        cx.notify();
    }

    fn run_ai(&mut self, cx: &mut Context<Self>) {
        let Modal::Ai(a) = &mut self.modal else { return };
        if a.busy {
            return;
        }
        let question = a.prompt.read(cx).value().to_string();
        if question.trim().is_empty() {
            return;
        }
        let (endpoint, model, key) = (a.endpoint.read(cx).value().to_string(), a.model.read(cx).value().to_string(), a.key.read(cx).value().to_string());
        let conn = a.conn.clone();
        a.busy = true;
        a.error = None;
        let _ = self.store.set_setting("ai_endpoint", &endpoint);
        let _ = self.store.set_setting("ai_model", &model);
        let _ = self.store.set_secret("ai-api-key", &key);
        // 表结构：当前标签连接里已读取的表与列
        let (schema, dialect, readonly) = {
            let cfg = conn.as_ref().and_then(|c| self.connections.iter().find(|x| x.id == *c));
            let cat = self.tabs.get(self.active).map(|t| t.catalog.borrow().clone()).unwrap_or_default();
            let schema: Vec<(String, Vec<String>)> = cat.tables.iter().map(|t| (t.clone(), cat.columns.get(&t.to_lowercase()).cloned().unwrap_or_default())).collect();
            (schema, cfg.map(|c| c.engine.dialect()).unwrap_or(sqlkit::Dialect::Postgres), cfg.is_some_and(|c| c.access == AccessMode::ReadOnly))
        };
        let body = sqlkit::ai::request_body(&model, sqlkit::ai::build_messages(dialect, &schema, &question, readonly));
        let tx = self.events_tx.clone();
        std::thread::spawn(move || {
            let r = drivers::ai::chat(&endpoint, &key, &body).and_then(|text| sqlkit::ai::parse_response(&text));
            let _ = tx.send(Event::Ai(r));
        });
        cx.notify();
    }

    fn render_ai(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Ai(a) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let (prompt, endpoint, model, key, show_cfg, busy, error) = (a.prompt.clone(), a.endpoint.clone(), a.model.clone(), a.key.clone(), a.show_cfg, a.busy, a.error.clone());
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(h_flex().gap_2().items_center().child(Icon::new(IconName::Sparkles).size_5().text_color(theme.primary)).child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("ai.title"))))
            .child(Input::new(&prompt))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("ai.note")))
            .when_some(error, |d, e| d.child(div().text_sm().text_color(theme.danger).child(self.loc(&e))))
            .child({
                let b = Button::new("ai-cfg").ghost().small().icon(if show_cfg { IconName::ChevronDown } else { IconName::ChevronRight }).label(self.t("ai.config"));
                b.on_click(cx.listener(|this, _, _, cx| {
                    if let Modal::Ai(a) = &mut this.modal {
                        a.show_cfg = !a.show_cfg;
                    }
                    cx.notify();
                }))
            })
            .when(show_cfg, |d| d.child(self.field("ai.endpoint", &endpoint, cx)).child(h_flex().gap_3().child(self.field("ai.model", &model, cx))).child(self.field("ai.key", &key, cx)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("ai-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                        this.modal = Modal::None;
                        cx.notify();
                    })))
                    .child(Button::new("ai-go").primary().small().icon(IconName::WandSparkles).label(if busy { self.t("ai.busy") } else { self.t("ai.generate") }).disabled(busy).on_click(cx.listener(|this, _, _, cx| this.run_ai(cx)))),
            );
        Some(self.overlay(cx, 640., body).into_any_element())
    }
}

fn conn_missing(conn: &Option<String>, l: Lang) -> Option<String> {
    if conn.is_none() { Some(tr(l, "ai.need_conn").to_string()) } else { None }
}

// ---------- 整库导出 / 传输 ----------
impl Shell {
    fn dump_to_file(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = self.tab_conn(self.active) else {
            self.toast = Some(self.t("import.pick_conn").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        };
        let Some(cfg) = self.connections.iter().find(|c| c.id == conn).cloned() else { return };
        let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("Downloads");
        let safe: String = cfg.name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        let path = dir.join(format!("db_boy-dump-{safe}-{}.sql", now_ms() / 1000));
        if let Some(s) = self.sessions.get(&conn) {
            let _ = s.worker.tx.send(Cmd::Dump { schema: Self::default_schema(&cfg), target: DumpTarget::File(path) });
        }
        self.toast = Some(self.t("transfer.running").to_string());
        self.toast_ok = true;
        cx.notify();
    }

    fn start_transfer(&mut self, cx: &mut Context<Self>) {
        let Modal::Transfer { to: Some(to) } = &self.modal else { return };
        let to = to.clone();
        let Some(from) = self.tab_conn(self.active) else { return };
        let (Some(src), Some(dst)) = (self.connections.iter().find(|c| c.id == from).cloned(), self.connections.iter().find(|c| c.id == to).cloned()) else { return };
        if !dst.access.allows(Kind::Ddl) || !dst.access.allows(Kind::Write) {
            self.toast = Some(self.t(if dst.access == AccessMode::ReadOnly { "blocked.readonly" } else { "blocked.mode" }).to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        }
        let (Some(ss), Some(ds)) = (self.sessions.get(&from), self.sessions.get(&to)) else { return };
        self.import_conn = Some(to.clone());
        let _ = ss.worker.tx.send(Cmd::Dump { schema: Self::default_schema(&src), target: DumpTarget::Conn(ds.worker.tx.clone()) });
        self.modal = Modal::None;
        self.toast = Some(self.t("transfer.running").to_string());
        self.toast_ok = true;
        cx.notify();
    }

    fn render_transfer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Transfer { to } = &self.modal else { return None };
        let theme = cx.theme().clone();
        let from = self.tab_conn(self.active);
        let to = to.clone();
        let chips: Vec<(String, String, u32)> = self.connections.iter().filter(|c| Some(&c.id) != from.as_ref() && self.sessions.get(&c.id).is_some_and(|s| s.state == ConnState::Ready)).map(|c| (c.id.clone(), c.name.clone(), c.color)).collect();
        let from_name = from.as_ref().and_then(|f| self.connections.iter().find(|c| c.id == *f)).map(|c| c.name.clone()).unwrap_or_default();
        let can = to.is_some();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("transfer.title")))
            .child(h_flex().gap_2().items_center().text_sm().child(div().font_weight(FontWeight::MEDIUM).child(from_name)).child(Icon::new(IconName::ArrowRight).size_4().text_color(theme.muted_foreground)))
            .child(
                v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("transfer.target"))).child(h_flex().gap_1().flex_wrap().children(chips.into_iter().enumerate().map(|(i, (id, name, color))| {
                    let on = to.as_deref() == Some(id.as_str());
                    h_flex()
                        .id(("xfer-chip", i))
                        .h(px(26.))
                        .px_2()
                        .gap_1p5()
                        .items_center()
                        .rounded_full()
                        .cursor_pointer()
                        .text_xs()
                        .border_1()
                        .border_color(if on { Hsla::from(rgb(color)) } else { theme.border })
                        .when(on, |d| d.bg(Hsla::from(rgb(color)).opacity(0.12)))
                        .child(div().size(px(6.)).rounded_full().bg(Hsla::from(rgb(color))))
                        .child(name)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.modal = Modal::Transfer { to: Some(id.clone()) };
                            cx.notify();
                        }))
                }))),
            )
            .child(div().text_xs().text_color(theme.warning).child(self.t("transfer.warn")))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("xfer-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                        this.modal = Modal::None;
                        cx.notify();
                    })))
                    .child(Button::new("xfer-go").primary().small().label(self.t("transfer.start")).disabled(!can).on_click(cx.listener(|this, _, _, cx| this.start_transfer(cx)))),
            );
        Some(self.overlay(cx, 560., body).into_any_element())
    }
}

// ---------- 会话恢复 ----------
impl Shell {
    /// 把打开的标签页存起来，下次启动还原；内容没变就不写库
    fn save_session(&mut self, cx: &mut Context<Self>) {
        let sess = store::session::Session {
            tabs: self.tabs.iter().map(|t| store::session::SessionTab { title: t.title.clone(), conn: t.conn.clone(), sql: t.editor.read(cx).value().to_string() }).collect(),
            active: self.active,
        };
        let enc = store::session::encode(&sess);
        if enc != self.last_session {
            let _ = self.store.set_setting("session", &enc);
            self.last_session = enc;
        }
    }

    fn restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let sess = store::session::decode(&self.store.setting("session").unwrap_or_default());
        if sess.tabs.is_empty() || store::session::is_trivial(&sess) {
            return false;
        }
        for t in &sess.tabs {
            let conn = t.conn.clone().filter(|c| self.connections.iter().any(|x| x.id == *c));
            if let Some(c) = &conn {
                self.connect(c, cx);
            }
            self.new_tab(conn, &t.sql, window, cx);
            if let Some(tab) = self.tabs.last_mut() {
                tab.title = t.title.clone();
            }
        }
        self.active = sess.active.min(self.tabs.len() - 1);
        true
    }
}

// ---------- 命令面板键盘操作 ----------
impl Shell {
    fn palette_query(&self, cx: &App) -> String {
        match &self.modal {
            Modal::Palette(i) => i.read(cx).value().to_string(),
            _ => String::new(),
        }
    }

    fn palette_move(&mut self, delta: i32, cx: &mut Context<Self>) {
        let n = self.palette_items(&self.palette_query(cx)).len();
        if n == 0 {
            return;
        }
        self.palette_sel = (self.palette_sel as i32 + delta).rem_euclid(n as i32) as usize; // 首尾循环
        self.palette_scroll.scroll_to_item(self.palette_sel);
        cx.notify();
    }

    fn palette_run_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.palette_items(&self.palette_query(cx));
        if let Some((_, _, _, it)) = items.into_iter().nth(self.palette_sel) {
            self.run_pitem(it, window, cx);
        }
    }
}

// ---------- 补全目录 ----------
impl Shell {
    /// 把已读取的表/列缓存整理给每个标签的补全器
    fn refresh_catalogs(&mut self) {
        for t in &self.tabs {
            let Some(conn) = &t.conn else { continue };
            let prefix = format!("{conn}\u{1}");
            let mut cat = crate::completion::Catalog::default();
            for (key, nodes) in &self.children {
                let Some(rest) = key.strip_prefix(&prefix) else { continue };
                let parts: Vec<&str> = rest.split('\u{1}').collect();
                match parts.len() {
                    1 => cat.tables.extend(nodes.iter().filter(|n| matches!(n.kind, SchemaKind::Table | SchemaKind::View)).map(|n| n.name.clone())),
                    2 => {
                        cat.columns.insert(parts[1].to_lowercase(), nodes.iter().filter(|n| n.kind == SchemaKind::Column).map(|n| n.name.clone()).collect());
                    }
                    _ => {}
                }
            }
            cat.tables.sort();
            cat.tables.dedup();
            *t.catalog.borrow_mut() = cat;
        }
    }
}

// ---------- XLSX 导出 ----------
impl Shell {
    fn export_xlsx(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let title = tab.title.clone();
        let table = tab.table.clone();
        let t = table.read(cx);
        let d = t.delegate();
        if d.columns.is_empty() {
            self.toast = Some(self.t("export.empty").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        }
        let cols: Vec<core_db::Column> = d.columns.iter().enumerate().map(|(i, c)| core_db::Column { name: c.name.to_string(), type_name: d.types.get(i).cloned().unwrap_or_default() }).collect();
        let rows = (0..d.buffer.len()).filter_map(|i| d.buffer.row(i));
        let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("Downloads");
        let path = dir.join(format!("db_boy-{title}-{}.xlsx", now_ms() / 1000));
        match core_db::xlsx::write_xlsx(&path, &format!("db_boy {title}"), &cols, rows) {
            Ok(_) => {
                self.toast = Some(trf(self.lang, "export.done", &[&path.display().to_string()]));
                self.toast_ok = true;
            }
            Err(e) => {
                self.toast = Some(e);
                self.toast_ok = false;
            }
        }
        cx.notify();
    }
}

// ---------- 格式化 ----------
impl Shell {
    fn format_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get(self.active) else { return };
        let text = t.editor.read(cx).value().to_string();
        // 按当前标签连接的方言格式化（MySQL / ClickHouse 的反斜杠转义和 `#` 注释）；没有连接按 Postgres
        let dialect = t.conn.as_ref().and_then(|c| self.connections.iter().find(|x| x.id == *c)).map(|c| c.engine.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
        let out = sqlkit::format::format_for(dialect, &text);
        if out.is_empty() || out.trim_end() == text.trim_end() {
            return;
        }
        t.editor.update(cx, |e, cx| e.set_value(out.trim_end().to_string(), window, cx));
    }
}

// ---------- 导出 ----------
impl Shell {
    /// 把当前标签的结果导出：写到 ~/Downloads，或复制到剪贴板。流式写文件，不再复制一份 100 万行。
    fn export_active(&mut self, fmt: Format, to_clipboard: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let dialect = tab.conn.as_ref().and_then(|c| self.connections.iter().find(|x| x.id == *c)).map(|c| c.engine.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
        let title = tab.title.clone();
        let table = tab.table.clone();
        let t = table.read(cx);
        let d = t.delegate();
        if d.columns.is_empty() {
            self.toast = Some(self.t("export.empty").to_string());
            self.toast_ok = false;
            cx.notify();
            return;
        }
        let cols: Vec<core_db::Column> = d.columns.iter().enumerate().map(|(i, c)| core_db::Column { name: c.name.to_string(), type_name: d.types.get(i).cloned().unwrap_or_default() }).collect();
        let rows = (0..d.buffer.len()).filter_map(|i| d.buffer.row(i));
        if to_clipboard {
            let s = core_db::export::export_string(fmt, dialect, "exported", &cols, rows);
            cx.write_to_clipboard(ClipboardItem::new_string(s));
            self.toast = None;
        } else {
            let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("Downloads");
            let path = dir.join(format!("db_boy-{title}-{}.{}", now_ms() / 1000, fmt.ext()));
            let res = std::fs::File::create(&path).map(std::io::BufWriter::new).and_then(|mut w| {
                use std::io::Write;
                let mut err = None;
                core_db::export::export(fmt, dialect, "exported", &cols, rows, &mut |p| {
                    if err.is_none() {
                        err = w.write_all(p.as_bytes()).err();
                    }
                });
                err.map_or_else(|| w.flush(), Err)
            });
            self.toast_ok = res.is_ok();
            self.toast = Some(match res {
                Ok(()) => trf(self.lang, "export.done", &[&path.display().to_string()]),
                Err(e) => e.to_string(),
            });
        }
        cx.notify();
    }
}

// ---------- 弹层 ----------
#[derive(Clone)]
enum PItem {
    NewConn,
    NewTab,
    Settings,
    ToggleTheme,
    Lang(Lang),
    Connect(String),
    Table(TreeRow),
    History(String),
    Export(core_db::export::Format, bool),
    ExportXlsx,
    Format,
    OpenSql,
    ImportCsv,
    ImportDbeaver,
    ImportDbx,
    DuckFile,
    Er,
    Diff,
    Explain,
    DumpFile,
    Transfer,
    EditKeymap,
    Ai,
    SaveSnippet,
    Snippet(String),
    Processes,
    Dictionary,
}

impl Shell {
    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ph = self.t("palette.placeholder");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::PressEnter { .. } => this.palette_run_selected(window, cx),
            InputEvent::Change => {
                this.palette_sel = 0;
                this.palette_scroll.scroll_to_item(0);
            }
            _ => {}
        })
        .detach();
        self.palette_sel = 0;
        let h = input.read(cx).focus_handle(cx);
        self.modal = Modal::Palette(input);
        window.defer(cx, move |window, cx| h.focus(window, cx));
        cx.notify();
    }

    fn palette_items(&self, q: &str) -> Vec<(IconName, String, String, PItem)> {
        let ql = q.to_lowercase();
        let hit = |s: &str| ql.is_empty() || s.to_lowercase().contains(&ql);
        let mut v: Vec<(IconName, String, String, PItem)> = vec![];
        let t = |k| tr(self.lang, k).to_string();
        for (icon, label, it) in [
            (IconName::Plus, t("sidebar.new"), PItem::NewConn),
            (IconName::SquareTerminal, t("editor.new_tab"), PItem::NewTab),
            (IconName::Settings, t("settings.title"), PItem::Settings),
            (IconName::SunMoon, t("settings.theme"), PItem::ToggleTheme),
            (IconName::WandSparkles, t("editor.format"), PItem::Format),
            (IconName::FileCode, t("editor.open_sql"), PItem::OpenSql),
            (IconName::FileUp, t("import.csv"), PItem::ImportCsv),
            (IconName::FileSearch, t("duck.open"), PItem::DuckFile),
            (IconName::Import, t("import.dbx"), PItem::ImportDbx),
            (IconName::Import, t("import.dbeaver"), PItem::ImportDbeaver),
            (IconName::Sparkles, t("ai.title"), PItem::Ai),
            (IconName::BookmarkPlus, t("snippets.save"), PItem::SaveSnippet),
            (IconName::Keyboard, t("keymap.edit"), PItem::EditKeymap),
            (IconName::Network, t("er.title"), PItem::Er),
            (IconName::DatabaseBackup, t("dump.file"), PItem::DumpFile),
            (IconName::DatabaseArrowDown, t("dump.transfer"), PItem::Transfer),
            (IconName::GitCompareArrows, t("diff.title"), PItem::Diff),
            (IconName::Activity, t("editor.explain"), PItem::Explain),
            (IconName::Gauge, t("proc.title"), PItem::Processes),
            (IconName::BookOpen, t("dict.title"), PItem::Dictionary),
        ] {
            if hit(&label) {
                v.push((icon, label, String::new(), it));
            }
        }
        for (fmt, name) in [(Format::Csv, "CSV"), (Format::Tsv, "TSV"), (Format::Json, "JSON"), (Format::Markdown, "Markdown"), (Format::Insert, "INSERT")] {
            for (copy, key, icon) in [(false, "export.file", IconName::Download), (true, "export.copy", IconName::Copy)] {
                let label = trf(self.lang, key, &[name]);
                if hit(&label) || hit(name) {
                    v.push((icon, label, String::new(), PItem::Export(fmt, copy)));
                }
            }
        }
        {
            let label = t("export.xlsx");
            if hit(&label) || hit("xlsx") || hit("excel") {
                v.push((IconName::FileSpreadsheet, label, String::new(), PItem::ExportXlsx));
            }
        }
        for l in Lang::ALL {
            let label = format!("{}: {}", self.t("settings.language"), l.native_name());
            if hit(&label) {
                v.push((IconName::Languages, label, String::new(), PItem::Lang(l)));
            }
        }
        for c in &self.connections {
            if hit(&c.name) {
                v.push((IconName::Database, c.name.clone(), c.engine.label().to_string(), PItem::Connect(c.id.clone())));
            }
        }
        // 已加载的表
        for c in &self.connections {
            let mut rows = vec![];
            self.push_children(c, &[], 1, "", &mut rows);
            for r in rows.into_iter().filter(|r| matches!(r.icon, IconName::Table | IconName::Eye)) {
                if !ql.is_empty() && hit(&r.label) {
                    v.push((r.icon, r.label.clone(), c.name.clone(), PItem::Table(r)));
                }
            }
        }
        for sn in self.store.snippets().unwrap_or_default() {
            if hit(&sn.name) || (!ql.is_empty() && hit(&sn.sql)) {
                v.push((IconName::Bookmark, format!("{} · {}", t("snippets.item"), sn.name), String::new(), PItem::Snippet(sn.sql)));
            }
        }
        if !ql.is_empty() {
            for h in self.store.history(q, 8).unwrap_or_default() {
                v.push((IconName::RotateCcwClock, h.sql.lines().next().unwrap_or("").to_string(), String::new(), PItem::History(h.sql)));
            }
        }
        v.truncate(40);
        v
    }

    fn run_pitem(&mut self, it: PItem, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = Modal::None;
        match it {
            PItem::NewConn => self.open_conn_form(None, window, cx),
            PItem::NewTab => {
                let conn = self.tabs.get(self.active).and_then(|t| t.conn.clone());
                self.new_tab(conn, "", window, cx)
            }
            PItem::Settings => self.modal = Modal::Settings,
            PItem::ToggleTheme => self.set_dark(!self.is_dark(), window, cx),
            PItem::Lang(l) => self.set_lang(l, cx),
            PItem::Export(f, copy) => self.export_active(f, copy, cx),
            PItem::ExportXlsx => self.export_xlsx(cx),
            PItem::Format => self.format_editor(window, cx),
            PItem::OpenSql => self.pick_file(FilePurpose::OpenSql, cx),
            PItem::ImportCsv => self.pick_file(FilePurpose::ImportCsv, cx),
            PItem::ImportDbeaver => self.import_dbeaver_default(cx),
            PItem::ImportDbx => self.import_dbx_default(cx),
            PItem::DuckFile => self.pick_file(FilePurpose::DuckFile, cx),
            PItem::Er => self.open_er(cx),
            PItem::Processes => self.open_process_list(cx),
            PItem::Dictionary => self.open_dictionary(cx),
            PItem::Ai => self.open_ai(window, cx),
            PItem::Snippet(sql) => {
                let conn = self.tabs.get(self.active).and_then(|t| t.conn.clone());
                self.new_tab(conn, &sql, window, cx)
            }
            PItem::SaveSnippet => {
                let Some(t) = self.tabs.get(self.active) else { return };
                let text = t.editor.read(cx).value().to_string();
                let d = self.tab_conn(self.active).and_then(|c| self.connections.iter().find(|x| x.id == c)).map(|c| c.engine.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
                let stmt = sqlkit::split::split_for(d, &text).into_iter().next().map(|s| s.text).unwrap_or_default();
                if !stmt.trim().is_empty() {
                    let name: String = stmt.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
                    let _ = self.store.save_snippet(&name, &stmt);
                    self.toast = Some(self.t("snippets.saved").to_string());
                    self.toast_ok = true;
                }
            }
            PItem::EditKeymap => {
                let p = keymap_path();
                if !p.exists() {
                    let _ = std::fs::write(&p, store::keymap::template());
                }
                let _ = std::process::Command::new("open").arg(&p).spawn();
            }
            PItem::DumpFile => self.dump_to_file(cx),
            PItem::Transfer => self.modal = Modal::Transfer { to: None },
            PItem::Diff => self.open_diff(cx),
            PItem::Explain => {
                self.explain_next = true;
                self.run(false, false, cx);
            }
            PItem::Connect(id) => self.connect(&id, cx),
            PItem::Table(r) => self.open_table(&r, window, cx),
            PItem::History(sql) => {
                let conn = self.tabs.get(self.active).and_then(|t| t.conn.clone());
                self.new_tab(conn, &sql, window, cx)
            }
        }
        cx.notify();
    }

    fn overlay(&self, cx: &mut Context<Self>, w: f32, body: impl IntoElement) -> impl IntoElement {
        let theme = cx.theme().clone();
        // 打开时：遮罩淡入、面板淡入并从下方 10px 滑到位（约 160ms，先快后慢）。元素 id 固定，弹窗关闭后状态释放，下次打开重新播放。
        let panel = div()
            .id("modal")
            .occlude()
            .when(matches!(self.modal, Modal::History(_)), |d| {
                // #23：历史面板允许点外部关闭；消费这次点击，避免误触背景操作。
                d.on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.modal = Modal::None;
                    cx.stop_propagation();
                    cx.notify();
                }))
            })
            .w(px(w))
            .max_h(px(700.))
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .border_1()
            .border_color(theme.border)
            .rounded(px(10.))
            .shadow_lg()
            .overflow_y_scroll()
            .child(body)
            .with_animation("modal-in", Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()), |d, t| d.opacity(0.4 + 0.6 * t).mt(px(10. * (1. - t))));
        div()
            .absolute()
            .size_full()
            .top_0()
            .left_0()
            .bg(gpui_kit::black().opacity(0.45))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(90.))
            .child(panel)
            .with_animation("overlay-in", Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()), |d, t| d.opacity(t))
    }

    /// 带固定底栏的弹窗：内容区可滚动、底栏（按钮）始终可见；最大高度随窗口，小窗口也不会把按钮挤出去。
    fn overlay_with_footer(&self, window: &Window, cx: &mut Context<Self>, w: f32, body: impl IntoElement, footer: impl IntoElement) -> impl IntoElement {
        let theme = cx.theme().clone();
        let max_h = (window.viewport_size().height - px(110.)).max(px(320.)).min(px(760.));
        let panel = v_flex()
            .id("modal")
            .occlude()
            .w(px(w))
            .max_h(max_h)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .border_1()
            .border_color(theme.border)
            .rounded(px(10.))
            .shadow_lg()
            .overflow_hidden()
            // 不能用 flex_1：外层高度是自动的，flex-basis 为 0 会把内容区压成 0 高
            .child(div().id("modal-body").min_h_0().overflow_y_scroll().child(body))
            .child(footer)
            .with_animation("modal-in", Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()), |d, t| d.opacity(0.4 + 0.6 * t).mt(px(10. * (1. - t))));
        div()
            .absolute()
            .size_full()
            .top_0()
            .left_0()
            .bg(gpui_kit::black().opacity(0.45))
            .flex()
            .justify_center()
            .items_start()
            .pt(px(60.))
            .child(panel)
            .with_animation("overlay-in", Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()), |d, t| d.opacity(t))
    }

    fn field(&self, label: &'static str, input: &Entity<InputState>, cx: &App) -> impl IntoElement {
        v_flex().gap_1().flex_1().child(div().text_xs().text_color(label_text(cx)).child(self.t(label))).child(Input::new(input))
    }

    fn seg<T: PartialEq + Copy + 'static>(&self, id: &'static str, items: Vec<(T, String)>, cur: T, cx: &mut Context<Self>, set: impl Fn(&mut ConnForm, T) + Copy + 'static) -> impl IntoElement {
        h_flex().gap_1().children(items.into_iter().enumerate().map(|(i, (v, label))| {
            let b = Button::new((id, i)).small().label(label);
            let b = if v == cur { b.primary() } else { b.outline() };
            b.on_click(cx.listener(move |this, _, _, cx| {
                if let Modal::Conn(f) = &mut this.modal {
                    set(f, v);
                }
                cx.notify();
            }))
        }))
    }

    fn render_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        match &self.modal {
            Modal::None => None,
            Modal::Er(_) => self.render_er(cx),
            Modal::Ai(_) => self.render_ai(cx),
            Modal::Transfer { .. } => self.render_transfer(cx),
            Modal::Diff(_) => self.render_diff(cx),
            Modal::Design(_) => self.render_design(window, cx),
            Modal::DataCmp(_) => self.render_datacmp(window, cx),
            Modal::Columns { .. } => self.render_columns(window, cx),
            Modal::Params(_) => self.render_params(window, cx),
            Modal::Kill(_) => self.render_kill(window, cx),
            Modal::Plan(_) => self.render_plan(window, cx),
            Modal::ValueFilter(_) => self.render_value_filter(window, cx),
            Modal::Lint(_) => self.render_lint(window, cx),
            Modal::Bulk(_) => self.render_bulk(window, cx),
            Modal::ErrorDetail(text) => {
                let text = text.clone();
                let copy = text.clone();
                let body = v_flex()
                    .p_5()
                    .gap_3()
                    .child(h_flex().gap_2().items_center().text_color(theme.danger).child(Icon::new(IconName::CircleX).size_5()).child(div().font_weight(FontWeight::SEMIBOLD).child(self.t("err.title"))))
                    .child(div().p_3().rounded_md().bg(theme.muted).font_family(crate::theme::MONO).text_sm().child(text));
                let footer = h_flex()
                    .gap_2()
                    .justify_end()
                    .px_5()
                    .py_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(Button::new("err-copy").outline().small().icon(IconName::Copy).label(self.t("err.copy")).on_click(cx.listener(move |this, _, _, cx| this.copy_text(copy.clone(), cx))))
                    .child(Button::new("err-close").primary().small().label(self.t("plan.close")).on_click(cx.listener(|this, _, _, cx| {
                        this.modal = Modal::None;
                        cx.notify();
                    })));
                Some(self.overlay_with_footer(window, cx, 620., body, footer).into_any_element())
            }
            Modal::Conn(f) => {
                let editing = f.editing.is_some();
                let sqlite = f.engine.is_file();
                let engines: Vec<(Engine, String)> = [Engine::Postgres, Engine::Mysql, Engine::Sqlite, Engine::DuckDb, Engine::ClickHouse, Engine::Redis].into_iter().map(|e| (e, e.label().to_string())).collect();
                let accesses = vec![(AccessMode::ReadOnly, self.t("access.readonly").to_string()), (AccessMode::ReadWrite, self.t("access.readwrite").to_string()), (AccessMode::Full, self.t("access.full").to_string())];
                let (url, name, host, port, user, password, database, group) = (f.url.clone(), f.name.clone(), f.host.clone(), f.port.clone(), f.user.clone(), f.password.clone(), f.database.clone(), f.group.clone());
                let (engine, access, color, msg) = (f.engine, f.access, f.color, f.message.clone());
                let (ssh_on, ssh_host, ssh_port, ssh_user, ssh_key) = (f.ssh_on, f.ssh_host.clone(), f.ssh_port.clone(), f.ssh_user.clone(), f.ssh_key.clone());
                let (ssl_mode, ssl_root_cert) = (f.ssl_mode, f.ssl_root_cert.clone());
                let ssl_modes: Vec<(&'static str, String)> = sqlkit::sslmode::MODES.iter().map(|m| (*m, m.to_string())).collect();
                let body = v_flex()
                    .p_5()
                    .gap_3()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(if editing { self.t("conn.edit") } else { self.t("sidebar.new") }))
                    .when(!editing, |d| d.child(self.field("conn.url", &url, cx)))
                    .child(v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("conn.engine"))).child(self.seg("eng", engines, engine, cx, |f, v| {
                        f.engine = v;
                    })))
                    .child(self.field("conn.name", &name, cx))
                    .when(!sqlite, |d| d.child(h_flex().gap_3().child(self.field("conn.host", &host, cx)).child(div().w(px(110.)).child(self.field("conn.port", &port, cx)))).child(h_flex().gap_3().child(self.field("conn.user", &user, cx)).child(self.field("conn.password", &password, cx))))
                    .child(h_flex().gap_3().child(self.field(if sqlite { "conn.file" } else { "conn.database" }, &database, cx)).child(self.field("conn.group", &group, cx)))
                    .child(v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("conn.access"))).child(self.seg("acc", accesses, access, cx, |f, v| f.access = v)))
                    .child(
                        v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("conn.color"))).child(h_flex().gap_2().children(COLORS.iter().enumerate().map(|(i, c)| {
                            let c = *c;
                            div()
                                .id(("color", i))
                                .size(px(22.))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(Hsla::from(rgb(c)))
                                .border_2()
                                .border_color(if c == color { theme.foreground } else { gpui_kit::transparent_black() })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Modal::Conn(f) = &mut this.modal {
                                        f.color = c;
                                    }
                                    cx.notify();
                                }))
                        }))),
                    )
                    .when(matches!(engine, Engine::Postgres | Engine::Mysql), |d| {
                        d.child(
                            v_flex()
                                .gap_2()
                                .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("ssl.title")))
                                .child(self.seg("ssl", ssl_modes, ssl_mode, cx, |f, v| f.ssl_mode = v))
                                .when(sqlkit::sslmode::uses_root_cert(ssl_mode), |d| d.child(self.field("ssl.root_cert", &ssl_root_cert, cx))),
                        )
                    })
                    .when(!sqlite, |d| {
                        let (ssh_on, sh, sp, su, sk) = (ssh_on, ssh_host.clone(), ssh_port.clone(), ssh_user.clone(), ssh_key.clone());
                        d.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    h_flex().gap_2().items_center().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("ssh.title"))).child({
                                        let b = Button::new("ssh-toggle").small().label(self.t("ssh.enable"));
                                        let b = if ssh_on { b.primary() } else { b.outline() };
                                        b.on_click(cx.listener(|this, _, _, cx| {
                                            if let Modal::Conn(f) = &mut this.modal {
                                                f.ssh_on = !f.ssh_on;
                                            }
                                            cx.notify();
                                        }))
                                    }),
                                )
                                .when(ssh_on, |d| {
                                    d.child(h_flex().gap_3().child(self.field("ssh.host", &sh, cx)).child(div().w(px(110.)).child(self.field("ssh.port", &sp, cx))).child(self.field("ssh.user", &su, cx))).child(self.field("ssh.key", &sk, cx))
                                }),
                        )
                    })
                    .when_some(msg, |d, (ok, m)| d.child(div().text_sm().text_color(if ok { theme.success } else { theme.danger }).child(self.loc(&m))))
                    ;
                let footer = h_flex()
                            .gap_2()
                            .justify_end()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(Button::new("test").outline().small().label(self.t("conn.test")).on_click(cx.listener(|this, _, _, cx| {
                                if let Modal::Conn(f) = &this.modal {
                                    let cfg = this.form_config(f, cx);
                                    worker::test(cfg, this.events_tx.clone());
                                }
                            })))
                            .child(div().flex_1())
                            .child(Button::new("cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                                this.modal = Modal::None;
                                cx.notify();
                            })))
                            .child(Button::new("save").primary().small().label(self.t("conn.save")).on_click(cx.listener(|this, _, _, cx| this.save_form(cx))));
                Some(self.overlay_with_footer(window, cx, 560., body, footer).into_any_element())
            }
            Modal::Palette(input) => {
                let input = input.clone();
                let q = input.read(cx).value().to_string();
                let items = self.palette_items(&q);
                let empty = items.is_empty();
                let sel = self.palette_sel.min(items.len().saturating_sub(1));
                let scroll = self.palette_scroll.clone();
                let body = v_flex()
                    .key_context("DbBoyPalette")
                    .child(div().p_2().border_b_1().border_color(theme.border).child(Input::new(&input).appearance(false)))
                    .child(v_flex().p_1().max_h(px(420.)).id("palette-list").overflow_y_scroll().track_scroll(&scroll).children(items.into_iter().enumerate().map(|(i, (icon, label, hint, it))| {
                        h_flex()
                            .id(("pal", i))
                            .h(px(34.))
                            .px_3()
                            .gap_2p5()
                            .items_center()
                            .rounded_md()
                            .cursor_pointer()
                            .when(i == sel, |d| d.bg(theme.accent))
                            .hover(|s| s.bg(theme.accent))
                            .child(Icon::new(icon).size_4().text_color(theme.muted_foreground))
                            .child(div().flex_1().truncate().text_sm().child(label))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(hint))
                            .on_click(cx.listener(move |this, _, w, cx| this.run_pitem(it.clone(), w, cx)))
                    })))
                    .when(empty, |d| d.child(div().p_6().text_center().text_sm().text_color(theme.muted_foreground).child(self.t("palette.no_match"))))
                    .child(div().h(px(30.)).px_3().flex().items_center().border_t_1().border_color(theme.border).text_xs().text_color(theme.muted_foreground).child(self.t("palette.hint")));
                Some(self.overlay(cx, 620., body).into_any_element())
            }
            Modal::History(_) => self.render_history(window, cx),
            Modal::Settings => {
                let langs = Lang::ALL;
                let body = v_flex()
                    .p_5()
                    .gap_4()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("settings.title")))
                    .child(v_flex().gap_2().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("settings.language"))).child(h_flex().gap_1().flex_wrap().children(langs.into_iter().enumerate().map(|(i, l)| {
                        let b = Button::new(("lang", i)).small().label(l.native_name());
                        let b = if l == self.lang { b.primary() } else { b.outline() };
                        b.on_click(cx.listener(move |this, _, _, cx| this.set_lang(l, cx)))
                    }))))
                    .child(v_flex().gap_2().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("settings.theme"))).child(h_flex().gap_1().flex_wrap().children(palette::PRESETS.iter().enumerate().map(|(i, p)| {
                        let id = p.id;
                        let b = Button::new(("theme", i)).small().label(p.name);
                        let b = if self.theme_id == id { b.primary() } else { b.outline() };
                        b.on_click(cx.listener(move |this, _, _, cx| this.set_theme(id, cx)))
                    }))))
                    .child(h_flex().justify_end().child(Button::new("close-settings").primary().small().label(self.t("settings.done")).on_click(cx.listener(|this, _, _, cx| {
                        this.modal = Modal::None;
                        cx.notify();
                    }))));
                Some(self.overlay(cx, 480., body).into_any_element())
            }
            Modal::ImportCsv(f) => {
                let theme2 = theme.clone();
                let types: Vec<String> = f.types.iter().map(|t| format!("{t:?}").to_lowercase()).collect();
                let header = f.parsed.header.clone();
                let sample: Vec<Vec<String>> = f.parsed.rows.iter().take(5).cloned().collect();
                let (n_rows, n_cols, create) = (f.parsed.rows.len(), header.len(), f.create);
                let table = f.table.clone();
                let sheets: Vec<(usize, String, bool)> = f.excel.as_ref().filter(|e| e.sheets.len() > 1).map(|e| e.sheets.iter().enumerate().map(|(i, n)| (i, n.clone(), i == e.cur)).collect()).unwrap_or_default();
                let error_cells = f.excel.as_ref().map(|e| e.error_cells).unwrap_or(0);
                let body = v_flex()
                    .p_5()
                    .gap_3()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("import.title")))
                    .child(self.field("import.target", &table, cx))
                    .when(!sheets.is_empty(), |d| {
                        d.child(
                            v_flex().gap_1().child(div().text_xs().text_color(theme.muted_foreground).child(self.t("import.sheet"))).child(h_flex().gap_1().flex_wrap().children(sheets.into_iter().map(|(i, name, on)| {
                                Button::new(("imp-sheet", i)).small().label(name).when(on, |b| b.primary()).when(!on, |b| b.outline()).on_click(cx.listener(move |this, _, _, cx| this.load_excel_sheet(i, cx)))
                            }))),
                        )
                    })
                    .child(div().text_xs().text_color(theme.muted_foreground).child(trf(self.lang, "import.preview", &[&n_rows.to_string(), &n_cols.to_string()])))
                    .when(error_cells > 0, |d| d.child(div().text_xs().text_color(theme.warning).child(trf(self.lang, "import.xlsx_errors", &[&error_cells.to_string()]))))
                    .child(
                        v_flex()
                            .p_2()
                            .rounded(px(5.))
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .font_family(crate::theme::MONO)
                            .text_xs()
                            .overflow_hidden()
                            .child(h_flex().gap_3().children(header.iter().zip(&types).map(|(h, t)| h_flex().w(px(110.)).gap_1().overflow_hidden().child(div().font_weight(FontWeight::MEDIUM).child(h.clone())).child(div().text_color(theme2.muted_foreground).child(t.clone())))))
                            .children(sample.into_iter().map(|r| h_flex().gap_3().text_color(theme2.muted_foreground).children(r.into_iter().map(|c| div().w(px(110.)).truncate().child(c))))),
                    )
                    .child({
                        let b = Button::new("imp-create").small().label(self.t("import.create"));
                        let b = if create { b.primary() } else { b.outline() };
                        b.on_click(cx.listener(|this, _, _, cx| {
                            if let Modal::ImportCsv(f) = &mut this.modal {
                                f.create = !f.create;
                            }
                            cx.notify();
                        }))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("imp-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                                this.modal = Modal::None;
                                cx.notify();
                            })))
                            .child(Button::new("imp-run").primary().small().label(self.t("import.run")).on_click(cx.listener(|this, _, _, cx| this.run_import(cx)))),
                    );
                Some(self.overlay(cx, 640., body).into_any_element())
            }
            Modal::EditPreview { tab, sql } => {
                let (tab, sql) = (*tab, sql.clone());
                let apply_sql = sql.clone();
                let body = v_flex()
                    .p_5()
                    .gap_3()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("edit.preview_title")))
                    .child(div().p_3().rounded(px(5.)).bg(theme.background).border_1().border_color(theme.border).font_family(crate::theme::MONO).text_sm().child(sql))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("e-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                                this.modal = Modal::None;
                                cx.notify();
                            })))
                            .child(Button::new("e-apply").primary().small().label(self.t("edit.apply")).on_click(cx.listener(move |this, _, _, cx| this.apply_update(tab, apply_sql.clone(), cx)))),
                    );
                Some(self.overlay(cx, 560., body).into_any_element())
            }
            Modal::Confirm { tab, sql, all } => {
                let (tab, sql, all) = (*tab, sql.clone(), *all);
                let body = v_flex()
                    .p_5()
                    .gap_3()
                    .child(h_flex().gap_2().items_center().text_color(theme.warning).child(Icon::new(IconName::TriangleAlert).size_5()).child(div().font_weight(FontWeight::SEMIBOLD).child(self.t("confirm.destructive"))))
                    .child(div().p_3().rounded_md().bg(theme.muted).font_family(theme.mono_font_family.clone()).text_sm().child(sql))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("c-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                                this.modal = Modal::None;
                                cx.notify();
                            })))
                            .child(Button::new("c-run").danger().small().label(self.t("confirm.run")).on_click(cx.listener(move |this, _, _, cx| {
                                this.modal = Modal::None;
                                this.active = tab;
                                this.run(all, true, cx);
                            }))),
                    );
                Some(self.overlay(cx, 520., body).into_any_element())
            }
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        if let Some((names, all)) = self.pending_params.take() {
            self.open_params(names, all, window, cx);
        }
        if let Some(ix) = self.pending_filter_clear.take() {
            if let Some(t) = self.tabs.get(ix) {
                t.filter.update(cx, |s, cx| s.set_value("", window, cx));
            }
            if self.refilter_after_clear.take() == Some(ix) {
                cx.spawn(async move |this, cx| {
                    let _ = this.update(cx, |this, cx| this.requery(ix, cx));
                })
                .detach();
            }
        }
        if std::mem::take(&mut self.lang_refresh) {
            let l = self.lang;
            self.search.update(cx, |s, cx| s.set_placeholder(tr(l, "sidebar.search"), window, cx));
            for t in &self.tabs {
                t.editor.update(cx, |e, cx| e.set_placeholder(tr(l, "editor.placeholder"), window, cx));
                t.filter.update(cx, |f, cx| f.set_placeholder(tr(l, "grid.filter"), window, cx));
            }
        }
        for (conn, text, title, run) in std::mem::take(&mut self.pending_tabs) {
            self.new_tab(conn, &text, window, cx);
            if let Some(t) = self.tabs.last_mut() {
                t.title = title;
            }
            if run {
                self.run(false, false, cx);
            }
        }
        self.take_pending_design(window, cx);
        if let Some((purpose, path)) = self.picked.take() {
            self.handle_picked(purpose, path, window, cx);
        }
        let modal_open = !matches!(self.modal, Modal::None);
        if self.modal_was_open && !modal_open && !self.find_open && self.edit.is_none() {
            if let Some(t) = self.tabs.get(self.active) {
                let h = t.editor.read(cx).focus_handle(cx);
                window.defer(cx, move |window, cx| h.focus(window, cx));
            }
        }
        self.modal_was_open = modal_open;
        let modal = self.render_modal(window, cx);
        let detail = self.render_detail(cx);
        div()
            .id("root")
            .key_context("DbBoy")
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .on_action(cx.listener(|this, _: &RunQuery, _, cx| this.run(false, false, cx)))
            .on_action(cx.listener(|this, _: &RunAll, _, cx| this.run(true, false, cx)))
            .on_action(cx.listener(|this, _: &StopQuery, _, cx| {
                this.stop(this.active);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NewTab, w, cx| {
                let conn = this.tabs.get(this.active).and_then(|t| t.conn.clone());
                this.new_tab(conn, "", w, cx)
            }))
            .on_action(cx.listener(|this, _: &CloseTab, w, cx| this.close_tab(this.active, w, cx)))
            .on_action(cx.listener(|this, _: &OpenPalette, w, cx| this.open_palette(w, cx)))
            .on_action(cx.listener(|this, _: &FindInResults, w, cx| this.open_find(w, cx)))
            .on_action(cx.listener(|this, _: &PaletteUp, _, cx| this.palette_move(-1, cx)))
            .on_action(cx.listener(|this, _: &PaletteDown, _, cx| this.palette_move(1, cx)))
            .on_action(cx.listener(|this, _: &CloseModal, _, cx| this.on_escape(cx)))
            .child(
                h_resizable("shell")
                    .child(resizable_panel().size(px(280.)).size_range(px(200.)..px(520.)).child(self.render_sidebar(window, cx)))
                    .child(resizable_panel().child(v_flex().size_full().min_w_0().child(h_flex().flex_1().min_h_0().child(div().flex_1().min_w_0().h_full().child(self.render_main(window, cx))).children(detail)).child(self.render_status(cx)))),
            )
            .children(modal)
    }
}
