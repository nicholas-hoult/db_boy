//! 开发自查：造一个 SQLite 演示库，依次渲染几个典型界面状态为 PNG（`--features snapshot`）。
//! 直接读渲染器的帧，不需要屏幕录制权限。

use std::path::PathBuf;
use std::time::Duration;

use core_db::{AccessMode, ConnectionConfig, Driver, Engine};
use gpui_kit::*;
use i18n::Lang;

use super::{Modal, Shell};

fn make_demo_db(path: &str) {
    let _ = std::fs::remove_file(path);
    let mut d = drivers::sqlite::SqliteDriver::open(path).expect("建演示库");
    for sql in [
        "create table customers(id integer primary key, name text not null, country text, vip boolean)",
        "create table orders(id integer primary key, customer_id integer references customers(id), amount real, status text, note text, created_at text)",
        "create index idx_orders_customer on orders(customer_id)",
        "create unique index u_customers_name on customers(name)",
        "create view big_orders as select * from orders where amount > 900",
        "insert into customers select x, 'Customer ' || x, case x % 4 when 0 then 'CN' when 1 then 'JP' when 2 then 'US' else 'ES' end, x % 5 = 0 from (with recursive c(x) as (select 1 union all select x+1 from c where x<200) select x from c)",
        "insert into orders select x, 1 + x % 200, round((x * 37 % 1000) + 0.5, 2), case x % 3 when 0 then 'paid' when 1 then 'pending' else 'shipped' end, case when x % 7 = 0 then null else 'note ' || x end, '2026-11-' || printf('%02d', 1 + x % 28) from (with recursive c(x) as (select 1 union all select x+1 from c where x<50000) select x from c)",
    ] {
        d.execute(sql, &mut |_| true).expect(sql);
    }
}

fn make_demo_db2(path: &str) {
    let _ = std::fs::remove_file(path);
    let mut d = drivers::sqlite::SqliteDriver::open(path).expect("建演示库2");
    for sql in [
        "create table customers(id integer primary key, name text not null, email text)",
        "create table orders(id integer primary key, customer_id integer references customers(id), amount real)",
        "create table items(id integer primary key, order_id integer references orders(id), sku text, qty integer)",
        "create unique index idx_customers_email on customers(email)",
        "insert into customers(id, name, email) values (1, 'Customer 1', 'a@x.io'), (2, 'Renamed', null), (3, 'Customer 3', null), (500, 'Extra', null)",
    ] {
        d.execute(sql, &mut |_| true).expect(sql);
    }
}

/// 性能实测（`DBBOY_PERF=1`）：流式加载 100 万行，测加载期间/空闲/滚到中间与末尾的帧耗时与内存。
fn perf(window: AnyWindowHandle, shell: Entity<Shell>, cx: &mut gpui_kit::App) {
    use std::time::Instant;
    cx.spawn(async move |cx| {
        let frame = |cx: &mut AsyncApp| -> f64 {
            let t = Instant::now();
            let _ = cx.update_window(window, |_, w, _| w.render_to_image());
            t.elapsed().as_secs_f64() * 1000.0
        };
        let rss = || -> u64 {
            let out = std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().parse::<u64>().unwrap_or(0) / 1024
        };
        let _ = shell.update(cx, |s, cx| {
            let mut c = ConnectionConfig::new("perf", "perf", Engine::Sqlite);
            c.database = ":memory:".into();
            s.connections.push(c);
            s.connect("perf", cx);
        });
        cx.background_executor().timer(Duration::from_millis(1500)).await;
        let idle_before = frame(cx);
        let rss0 = rss();
        let sql = "with recursive c(x) as (select 1 union all select x+1 from c where x<1000000) select x as id, 'Customer ' || x as name, x*1.5 as amount, case when x%7=0 then null else 'note '||x end as note, '2026-11-12' as day from c";
        let t0 = Instant::now();
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.new_tab(Some("perf".into()), sql, w, cx);
                s.run(false, true, cx);
            })
        });
        let mut during: Vec<f64> = vec![];
        let mut peak_rss = 0;
        let rows = loop {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            during.push(frame(cx));
            peak_rss = peak_rss.max(rss());
            let st = shell.update(cx, |s, cx| {
                let t = &s.tabs[s.active];
                (t.running, t.table.read(cx).delegate().buffer.len())
            });
            if !st.0 {
                break st.1;
            }
            if t0.elapsed().as_secs() > 120 {
                break 0;
            }
        };
        let load_ms = t0.elapsed().as_millis();
        let rss_loaded = rss();
        let idle_after = (0..5).map(|_| frame(cx)).sum::<f64>() / 5.0;
        let at = |row: usize, cx: &mut AsyncApp| -> f64 {
            let _ = shell.update(cx, |s, cx| {
                let t = s.tabs[s.active].table.clone();
                t.update(cx, |t, cx| t.scroll_to_row(row, cx));
            });
            let mut v = vec![];
            for _ in 0..5 {
                v.push(frame(cx));
            }
            v.iter().sum::<f64>() / v.len() as f64
        };
        let mid = at(rows / 2, cx);
        let end = at(rows.saturating_sub(1), cx);
        let top = at(0, cx);
        let avg = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
        let max = during.iter().cloned().fold(0.0, f64::max);
        eprintln!("PERF rows={rows} 加载总耗时={load_ms}ms 内存: 空闲={rss0}MB 加载中峰值={peak_rss}MB 加载后={rss_loaded}MB");
        eprintln!("PERF 帧耗时(ms): 空闲(无数据)={idle_before:.1} 加载期间 平均={:.1} 最大={max:.1} | 加载后空闲={idle_after:.1} | 滚到中间={mid:.1} 末尾={end:.1} 顶部={top:.1}", avg(&during));
        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}

pub fn run(dir: PathBuf, window: AnyWindowHandle, shell: Entity<Shell>, cx: &mut gpui_kit::App) {
    if std::env::var("DBBOY_PERF").is_ok() {
        return perf(window, shell, cx);
    }
    cx.spawn(async move |cx| {
        std::fs::create_dir_all(&dir).expect("建不了截图目录");
        let db = dir.join("demo.db").to_string_lossy().to_string();
        make_demo_db(&db);
        let dir_for_demo3 = dir.join("demo3.db").to_string_lossy().to_string();
        let _ = std::fs::remove_file(&dir_for_demo3);
        let db2 = dir.join("demo2.db").to_string_lossy().to_string();
        make_demo_db2(&db2);
        let shot = |name: &str, cx: &mut AsyncApp| {
            let path = dir.join(format!("{name}.png"));
            match cx.update_window(window, |_, window, _| window.render_to_image()) {
                Ok(Ok(img)) => {
                    img.save(&path).expect("写不了 PNG");
                    eprintln!("截图 {}", path.display());
                }
                Ok(Err(e)) => eprintln!("渲染失败 {name}：{e}"),
                Err(e) => eprintln!("窗口不可用：{e}"),
            }
        };
        let wait = |ms: u64, cx: &mut AsyncApp| cx.background_executor().timer(Duration::from_millis(ms));

        // 0. 空状态（每次从深色 + 简中开始，不受上次运行存下的设置影响）
        let _ = cx.update_window(window, |_, w, cx| shell.update(cx, |s, cx| s.set_dark(true, w, cx)));
        let _ = shell.update(cx, |s, cx| {
            s.set_lang(Lang::ZhCn, cx);
            cx.notify();
        });
        wait(600, cx).await;
        shot("01-empty", cx);

        // 1. 加连接并连接
        let _ = shell.update(cx, |s, cx| {
            let mut c = ConnectionConfig::new("demo", "演示库 demo.db", Engine::Sqlite);
            c.database = db.clone();
            c.color = 0x34C38F;
            c.group = "开发".into();
            let mut p = ConnectionConfig::new("prod", "生产 · orders-db", Engine::Postgres);
            p.host = "db.internal".into();
            p.color = 0xF0616D;
            p.access = AccessMode::ReadOnly;
            p.group = "生产".into();
            s.connections.retain(|x| x.id != "demo" && x.id != "prod");
            let mut c3 = ConnectionConfig::new("demo3", "空库 demo3", Engine::Sqlite);
            c3.database = dir_for_demo3.clone();
            c3.color = 0xB07CFF;
            s.connections.retain(|x| x.id != "demo3");
            s.connections.push(c3);
            let mut c2 = ConnectionConfig::new("demo2", "演示库 2", Engine::Sqlite);
            c2.database = db2.clone();
            c2.color = 0x4C8DFF;
            c2.group = "开发".into();
            s.connections.retain(|x| x.id != "demo2");
            for c in [c, p, c2] {
                let _ = s.store.save_connection(&c);
                s.connections.push(c);
            }
            s.connect("demo", cx);
            s.connect("demo2", cx);
            s.connect("demo3", cx);
        });
        wait(1500, cx).await;
        shot("02-connected", cx);

        // 2. 打开 orders 表（5 万行里取 1000）
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.new_tab(Some("demo".into()), "SELECT o.id, c.name, c.country, o.amount, o.status, o.note, o.created_at\nFROM orders o JOIN customers c ON c.id = o.customer_id\nWHERE o.amount > 500\nORDER BY o.amount DESC\nLIMIT 1000;", w, cx);
                s.run(false, true, cx);
            })
        });
        wait(1500, cx).await;
        shot("03-query", cx);

        // 2b. 单表查询：详情面板、排序 + 过滤、编辑 + UPDATE 预览
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.new_tab(Some("demo".into()), "SELECT * FROM orders LIMIT 500", w, cx);
                s.run(false, true, cx);
            })
        });
        wait(1500, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let ix = s.active;
            s.tabs[ix].selected = Some(2);
            s.detail_open = true;
            s.ensure_pk_loaded(cx);
            cx.notify();
        });
        wait(900, cx).await;
        shot("08-detail", cx);

        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                let id = s.tabs[ix].id;
                s.tabs[ix].filter.update(cx, |f, cx| f.set_value("status = 'paid' AND amount > 900", w, cx));
                s.on_sort(id, 2, 2, cx); // amount 降序
            })
        });
        wait(1500, cx).await;
        shot("09-sorted-filtered", cx);

        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].selected = Some(0);
                s.start_edit(0, 3, w, cx); // status 列
            })
        });
        wait(700, cx).await;
        shot("10-edit", cx);
        let _ = shell.update(cx, |s, cx| {
            if let Some(e) = &s.edit {
                e.input.update(cx, |i, _| { let _ = i; });
            }
            s.commit_edit(cx);
        });
        wait(500, cx).await;
        shot("11-edit-preview", cx);
        let sql = shell.update(cx, |s, _| match &s.modal { Modal::EditPreview { sql, .. } => sql.clone(), _ => String::new() });
        eprintln!("UPDATE 预览：{sql}");
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });

        // 2c. CSV 导入：引号里的逗号、空值、整数/小数推断
        let csv = dir.join("people.csv");
        std::fs::write(&csv, "id,name,score\n1,Ada,9.5\n2,\"Lin, Bo\",8\n3,,7\n").expect("写 CSV");
        let _ = shell.update(cx, |s, cx| {
            s.picked = Some((super::FilePurpose::ImportCsv, csv.clone()));
            cx.notify();
        });
        wait(600, cx).await;
        shot("12-import-csv", cx);
        let _ = shell.update(cx, |s, cx| s.run_import(cx));
        wait(900, cx).await;
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.new_tab(Some("demo".into()), "SELECT * FROM people", w, cx);
                s.run(false, true, cx);
            })
        });
        wait(1200, cx).await;
        shot("13-imported", cx);

        // 2d. 连接表单 + SSH
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.open_conn_form(Some("prod".into()), w, cx);
                if let Modal::Conn(f) = &mut s.modal {
                    f.ssh_on = true;
                }
            })
        });
        wait(600, cx).await;
        shot("14-conn-ssh", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });

        // 2e. ER 图 / DDL / Schema 对比
        let _ = shell.update(cx, |s, cx| {
            s.active = s.tabs.len() - 1;
            s.open_er(cx);
        });
        wait(1000, cx).await;
        shot("15-er", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            s.request_defs("demo", "main".into(), super::DefsPurpose::Ddl { conn: "demo".into(), table: "orders".into() });
            cx.notify();
        });
        wait(1000, cx).await;
        shot("16-ddl", cx);
        // 表设计器：打开 orders，改一个列名并加一列，看实时生成的 ALTER
        let _ = shell.update(cx, |s, cx| {
            s.request_defs("demo", "main".into(), super::DefsPurpose::Design { conn: "demo".into(), table: "orders".into() });
            cx.notify();
        });
        wait(1200, cx).await;
        let _ = shell.update(cx, |s, cx| {
            if let Modal::Design(d) = &s.modal {
                let first = d.rows.get(3).map(|r| r.name.clone());
                if let (Some(input), Some(w)) = (first, Some(window)) {
                    let _ = w.update(cx, |_, window, cx| input.update(cx, |i, cx| i.set_value("state", window, cx)));
                }
            }
            cx.notify();
        });
        wait(600, cx).await;
        shot("25-designer", cx);
        // 数据比对：demo.customers 对 demo2.customers，按主键找差异
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.modal = Modal::None;
                s.open_datacmp("demo", "main", "customers", w, cx);
                s.cmp_set_target("demo2");
                s.run_datacmp(cx);
            })
        });
        wait(1500, cx).await;
        shot("26-datacmp", cx);
        // 列管理：隐藏 note、固定 status，再看网格
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.modal = Modal::None;
                s.new_tab(Some("demo".into()), "SELECT * FROM orders", w, cx);
                s.run(false, true, cx);
            })
        });
        wait(1200, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let tab = s.tabs[s.active].id;
            s.edit_layout(tab, cx, |l, all| l.toggle_hidden("note", all));
            s.edit_layout(tab, cx, |l, _| {
                l.toggle_pinned("status");
                true
            });
        });
        wait(500, cx).await;
        shot("28-grid-layout", cx);
        let _ = shell.update(cx, |s, cx| {
            let tab = s.tabs[s.active].id;
            s.modal = Modal::Columns { tab };
            cx.notify();
        });
        wait(500, cx).await;
        shot("27-columns", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.open_find(w, cx);
                if let Some(f) = s.find.clone() {
                    f.update(cx, |i, cx| i.set_value("pending", w, cx));
                }
                s.recompute_find(cx);
            })
        });
        wait(600, cx).await;
        shot("29-find", cx);
        let _ = shell.update(cx, |s, cx| s.close_find(cx));
        // 完整路径：编辑器里写带参数的 SQL → 执行 → 弹窗 → 填值 → 确认 → 看真实结果
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select count(*) as n from orders where status = :status and amount > :min_amount", w, cx));
                s.param_memory.insert("status".into(), "pending".into());
                s.run(false, false, cx);
            })
        });
        wait(800, cx).await;
        shot("30-params", cx);
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                if let Modal::Params(p) = &s.modal {
                    p.inputs[1].update(cx, |i, cx| i.set_value("900", w, cx));
                }
                s.submit_params(cx);
            })
        });
        wait(1500, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let d = s.tabs[s.active].table.read(cx).delegate();
            let n = d.buffer.cell(0, 0).map(|v| v.display());
            eprintln!("PARAMS_RESULT count={:?} last_sql={:?}", n, s.last_sql.get(&s.tabs[s.active].id));
        });
        shot("31-params-result", cx);
        // 终止会话：造一个形如进程列表的结果，选中一行应出现按钮；弹窗直接构造（SQLite 没有进程列表，走不到真实的终止）
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select 4242 as pid, 'alice' as user, 'shop' as database, 'active' as state, '00:00:03' as running_for, null as wait_event, 'select * from big_orders where amount > 100' as query", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1200, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let ix = s.active;
            s.tabs[ix].selected = Some(0);
            cx.notify();
        });
        wait(500, cx).await;
        shot("32-kill-button", cx);
        let _ = shell.update(cx, |s, cx| {
            let ix = s.active;
            let sess = s.selected_session(ix, cx);
            eprintln!("KILL_SELECTED {:?}", sess);
            if let Some((id, user, query)) = sess {
                s.modal = Modal::Kill(Box::new(super::proc::KillState { conn: "demo".into(), origin: ix, id, user, query, sql: format!("SELECT pg_terminate_backend({id})") }));
            }
            cx.notify();
        });
        wait(600, cx).await;
        shot("33-kill-confirm", cx);
        // Explain 可视化：真实 SQLite 的 EXPLAIN QUERY PLAN，应弹出缩进树并标出全表扫描
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.modal = Modal::None;
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select * from sqlite_master a join sqlite_master b on a.name = b.tbl_name order by a.name", w, cx));
                s.explain_next = true;
                s.run(false, false, cx);
            })
        });
        wait(1500, cx).await;
        let _ = shell.update(cx, |s, _| {
            if let Modal::Plan(p) = &s.modal {
                let shape: Vec<(usize, String, bool)> = p.plan.nodes.iter().map(|n| (n.depth, n.label.clone(), n.full_scan)).collect();
                eprintln!("PLAN_NODES {:?}", shape);
            } else {
                eprintln!("PLAN_NODES none");
            }
        });
        shot("34-explain-plan", cx);
        // 二进制字段：行详情里应显示类型（PNG）、大小和十六进制转储
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.modal = Modal::None;
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select 1 as id, x'89504e470d0a1a0a0000000d4948445200000010000000100806000000' as img, zeroblob(3) as pad", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1200, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let ix = s.active;
            s.tabs[ix].selected = Some(0);
            s.detail_open = true;
            cx.notify();
        });
        wait(600, cx).await;
        shot("35-bytes-detail", cx);
        // 图片预览：真实 PNG（48×24 渐变）应被画出来；头对但数据不全的"坏图"应显示解码失败的回退文案
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select 1 as id, x'89504e470d0a1a0a0000000d4948445200000030000000180806000000bcfd7edc0000055149444154789c15cf11c3c2080000d04f4e26d124192593689244c9249a249368928c92499424a3640751924ca2491225499424a32489ee5ef07ec0fbfbfbfbf7bf7f08181032246244cc9884095366a4ccc95890b3a46045c99a8a0d5b76d4ec693870e444cb998e0b576edc79f0e445cf9b0f5ffefe02010206840c891811332661c2941929733216e42c295851b2a662c3961d357b1a0e1c39d172a6e3c2951b771e3c79d1f3e6c337f80542010206840c891811332661c2941929733216e42c295851b2a662c3961d357b1a0e1c39d172a6e3c2951b771e3c79d1f3e6c337fc0522010206840c891811332661c2941929733216e42c295851b2a662c3961d357b1a0e1c39d172a6e3c2951b771e3c79d1f3e6c337fa0562010206840c891811332661c2941929733216e42c295851b2a662c3961d357b1a0e1c39d172a6e3c2951b771e3c79d1f3e6c337fe0512010206840c891811332661c2941929733216e42c295851b2a662c3961d357b1a0e1c39d172a6e3c2951b771e3c79d1f3e6c337f905a602040c0819123122664cc284293352e6642cc85952b0a2644dc5862d3b6af6341c3872a2e54cc7852b37ee3c78f2a2e7cd87eff417480508181032246244cc9884095366a4ccc95890b3a46045c99a8a0d5b76d4ec693870e444cb998e0b576edc79f0e445cf9b0fdff417c80408181032246244cc9884095366a4ccc95890b3a46045c99a8a0d5b76d4ec693870e444cb998e0b576edc79f0e445cf9b0fdfec17c80508181032246244cc9884095366a4ccc95890b3a46045c99a8a0d5b76d4ec693870e444cb998e0b576edc79f0e445cf9b0fdffc17280408181032246244cc9884095366a4ccc95890b3a46045c99a8a0d5b76d4ec693870e444cb998e0b576edc79f0e445cf9b0fdfe217280508181032246244cc9884095366a4ccc95890b3a46045c99a8a0d5b76d4ec693870e444cb998e0b576edc79f0e445cf9b0fdff217a80408181032246244cc9884095366a4ccc95890b3a46045c99a8a0d5b76d4ec693870e444cb998e0b576edc79f0e445cf9b0fdfea17d80a1030206448c48898310913a6cc489993b1206749c18a9235151bb6eca8d9d370e0c88996331d17aedcb8f3e0c98b9e371fbedb5fa016206040c8908811316312264c999132276341ce928215256b2a366cd951b3a7e1c091132d673a2e5cb971e7c193173d6f3e7ceb5fa011206040c8908811316312264c999132276341ce928215256b2a366cd951b3a7e1c091132d673a2e5cb971e7c193173d6f3e7c9b5fe02840c0809021112362c6244c983223654ec6829c25052b4ad6546cd8b2a3664fc38123275ace745cb872e3ce83272f7ade7cf81e7f815680800121432246c48c4998306546ca9c8c05394b0a5694aca9d8b06547cd9e8603474eb49ce9b870e5c69d074f5ef4bcf9f06d7f814e80800121432246c48c4998306546ca9c8c05394b0a5694aca9d8b06547cd9e8603474eb49ce9b870e5c69d074f5ef4bcf9f0ed7e81ab0001034286448c8819933061ca8c9439190b729614ac285953b161cb8e9a3d0d078e9c6839d371e1ca8d3b0f9ebce879f3e17bfd05ee02040c0819123122664cc284293352e6642cc85952b0a2644dc5862d3b6af6341c3872a2e54cc7852b37ee3c78f2a2e7cd87effd17780a1030206448c48898310913a6cc489993b1206749c18a9235151bb6eca8d9d370e0c88996331d17aedcb8f3e0c98b9e371fbecf5fa017206040c8908811316312264c999132276341ce928215256b2a366cd951b3a7e1c091132d673a2e5cb971e7c193173d6f3e7cfb5fe02340c0809021112362c6244c983223654ec6829c25052b4ad6546cd8b2a3664fc38123275ace745cb872e3ce83272f7ade7cf8f23fb1e29fb62b8fc57f0000000049454e44ae426082' as img, x'89504e470d0a1a0a0000000d49484452000000100000001008' as broken", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1200, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let ix = s.active;
            s.tabs[ix].selected = Some(0);
            cx.notify();
        });
        wait(900, cx).await;
        shot("40-image-preview", cx);
        // 只留"坏图"一列，详情面板不被截断，才能看到回退文案
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select x'89504e470d0a1a0a0000000d49484452000000100000001008' as broken", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1200, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let ix = s.active;
            s.tabs[ix].selected = Some(0);
            cx.notify();
        });
        wait(900, cx).await;
        shot("40b-image-broken", cx);
        // Excel 导入：真实 xlsx（两个工作表：订单 / 客户）。路径从环境变量取，没设就跳过
        if let Ok(xlsx) = std::env::var("DBBOY_SNAP_XLSX") {
            let _ = cx.update_window(window, |_, w, cx| {
                shell.update(cx, |s, cx| s.handle_picked(super::FilePurpose::ImportCsv, std::path::PathBuf::from(&xlsx), w, cx))
            });
            wait(1200, cx).await;
            let _ = shell.update(cx, |s, _| {
                if let Modal::ImportCsv(f) = &s.modal {
                    eprintln!("XLSX_SHEET header={:?} rows={:?} types={:?} sheets={:?} errors={:?}", f.parsed.header, f.parsed.rows, f.types, f.excel.as_ref().map(|e| e.sheets.clone()), f.excel.as_ref().map(|e| e.error_cells));
                } else {
                    eprintln!("XLSX_SHEET modal not open");
                }
            });
            shot("43-import-excel", cx);
            // 切到第二个工作表再切回来
            let _ = shell.update(cx, |s, cx| s.load_excel_sheet(1, cx));
            wait(500, cx).await;
            let _ = shell.update(cx, |s, _| {
                if let Modal::ImportCsv(f) = &s.modal {
                    eprintln!("XLSX_SHEET2 header={:?} rows={:?}", f.parsed.header, f.parsed.rows);
                }
            });
            let _ = shell.update(cx, |s, cx| s.load_excel_sheet(0, cx));
            wait(300, cx).await;
            // 真的导入到 demo（SQLite）的新表里，再查出来核对
            let _ = cx.update_window(window, |_, w, cx| {
                shell.update(cx, |s, cx| {
                    if let Modal::ImportCsv(f) = &s.modal {
                        f.table.update(cx, |t, cx| t.set_value("xl_orders", w, cx));
                    }
                    s.run_import(cx);
                })
            });
            wait(2000, cx).await;
            let _ = cx.update_window(window, |_, w, cx| {
                shell.update(cx, |s, cx| {
                    let ix = s.active;
                    s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select * from xl_orders order by 1", w, cx));
                    s.run(false, false, cx);
                })
            });
            wait(1500, cx).await;
            let _ = shell.update(cx, |s, cx| {
                let d = s.tabs[s.active].table.read(cx).delegate();
                eprintln!("XLSX_IMPORTED cols={:?}", d.columns.iter().map(|c| c.name.to_string()).collect::<Vec<_>>());
                for r in 0..d.buffer.len() {
                    eprintln!("XLSX_ROW {:?}", d.buffer.row(r).map(|v| v.iter().map(|x| x.display()).collect::<Vec<_>>()));
                }
                eprintln!("XLSX_TOAST {:?}", s.toast);
            });
            shot("43c-import-excel-result", cx);
        }
        // 错误提示：较长的错误在状态栏里被截断，应出现「详情」，点开能看完整内容
        let _ = shell.update(cx, |s, cx| {
            s.toast = Some("duplicate key value violates unique constraint \"orders_customer_id_order_no_key\"\nDETAIL:  Key (customer_id, order_no)=(42, A-1001) already exists.".into());
            s.toast_ok = false;
            cx.notify();
        });
        wait(500, cx).await;
        shot("44-error-toast", cx);
        let _ = shell.update(cx, |s, cx| {
            let t = s.toast.clone().unwrap_or_default();
            s.modal = Modal::ErrorDetail(t);
            s.toast = None;
            cx.notify();
        });
        wait(400, cx).await;
        shot("44b-error-detail", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });
        // 批量设置：结果带基础 WHERE（amount > 900），过滤框再加 status = 'pending'，把 status 批量改成 paid；
        // 用前后的计数核对「范围内的改了、范围外的没动」
        let count_sql = "select sum(amount > 900 and status = 'pending') as scoped, sum(status = 'pending') as pending_all, sum(status = 'paid') as paid_all from orders";
        let read_counts = |label: &'static str, cx: &mut AsyncApp| {
            let _ = shell.update(cx, |s, cx| {
                let d = s.tabs[s.active].table.read(cx).delegate();
                eprintln!("BULK_{label} {:?}", (0..3).map(|c| d.buffer.cell(0, c).map(|v| v.display())).collect::<Vec<_>>());
            });
        };
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value(count_sql, w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1500, cx).await;
        read_counts("BEFORE", cx);
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select id, status, amount from orders where amount > 900", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1800, cx).await;
        // 运行新查询会登记「下次渲染时清空过滤框」；快照环境只在截图时渲染，先渲染一次把它消化掉，再设过滤文字
        shot("41-pre-bulk", cx);
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].filter.update(cx, |f, cx| f.set_value("status = 'pending'", w, cx));
                // 没按回车就打开：应提示「过滤还没应用」并禁止执行
                let id = s.tabs[ix].id;
                s.open_bulk_edit(id, 1, w, cx);
            })
        });
        wait(500, cx).await;
        let _ = shell.update(cx, |s, cx| eprintln!("BULK_STALE {}", s.bulk_stale_for_snapshot(cx)));
        shot("41a-bulk-stale", cx);
        // 按回车应用过滤（requery），再重新打开
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.modal = Modal::None;
                s.requery(ix, cx);
                let _ = w;
            })
        });
        wait(1800, cx).await;
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let id = s.tabs[s.active].id;
                s.open_bulk_edit(id, 1, w, cx);
                if let Modal::Bulk(v) = &s.modal {
                    v.value.update(cx, |i, cx| i.set_value("paid", w, cx));
                }
            })
        });
        wait(600, cx).await;
        let _ = shell.update(cx, |s, cx| eprintln!("BULK_STALE_AFTER {}", s.bulk_stale_for_snapshot(cx)));
        let _ = shell.update(cx, |s, cx| eprintln!("BULK_SQL {:?}", s.bulk_sql(cx)));
        shot("41-bulk-edit", cx);
        let _ = shell.update(cx, |s, cx| s.apply_bulk(cx));
        wait(2500, cx).await;
        let _ = shell.update(cx, |s, _| eprintln!("BULK_TOAST {:?} ok={}", s.toast, s.toast_ok));
        shot("42-bulk-result", cx);
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].filter.update(cx, |f, cx| f.set_value("", w, cx));
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value(count_sql, w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1500, cx).await;
        read_counts("AFTER", cx);
        // 列值筛选：「列」弹窗里点漏斗 → 勾选 → 应用，过滤框应被填入条件，结果只剩勾选的行
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.detail_open = false;
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select column1 as id, column2 as tag from (values (1,'a'),(2,'b'),(3,'a'),(4,null),(5,'c'),(6,'a'),(7,'it''s'))", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1200, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let id = s.tabs[s.active].id;
            s.modal = Modal::Columns { tab: id };
            cx.notify();
        });
        wait(500, cx).await;
        shot("36-columns-filter-button", cx);
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let id = s.tabs[s.active].id;
                s.open_value_filter(id, 1, w, cx);
                if let Modal::ValueFilter(v) = &mut s.modal {
                    let pick: Vec<usize> = v.tally.entries.iter().enumerate().filter(|(_, e)| e.label == "a" || e.label == "it's").map(|(i, _)| i).collect();
                    eprintln!("VF_ENTRIES {:?}", v.tally.entries.iter().map(|e| (e.label.clone(), e.count)).collect::<Vec<_>>());
                    v.picked.extend(pick);
                }
            })
        });
        wait(500, cx).await;
        shot("37-value-filter", cx);
        let _ = cx.update_window(window, |_, w, cx| shell.update(cx, |s, cx| s.apply_value_filter(w, cx)));
        wait(1500, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let t = &s.tabs[s.active];
            let n = t.table.read(cx).delegate().buffer.len();
            eprintln!("VF_RESULT rows={} filter={:?} err={:?}", n, t.filter.read(cx).value().to_string(), t.error);
        });
        shot("38-value-filter-result", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            s.tabs[s.active].selected = None;
            cx.notify();
        });
        // 39 SQL 诊断：状态栏计数 + 问题列表
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select a, b, from t where c = null;\ndelete from t;\nselect 'abc", w, cx));
            })
        });
        wait(600, cx).await;
        let _ = shell.update(cx, |s, cx| {
            eprintln!("LINT_COUNTS {:?}", s.lint_counts(s.active, cx));
            cx.notify();
        });
        wait(500, cx).await;
        shot("39-lint-chip", cx);
        let _ = shell.update(cx, |s, cx| s.open_lint(cx));
        wait(500, cx).await;
        shot("39-lint", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });
        let _ = shell.update(cx, |s, cx| {
            s.open_diff(cx);
            if let Modal::Diff(d) = &mut s.modal {
                d.a = Some("demo".into());
                d.b = Some("demo2".into());
            }
            s.run_diff(cx);
        });
        wait(1200, cx).await;
        shot("17-diff", cx);
        // 结构同步直接执行：把 demo2（目标）改成和 demo（源）一致。目标连接设为「完全」模式（含 DROP），先看确认面板再真的执行
        let _ = shell.update(cx, |s, cx| {
            if let Some(c) = s.connections.iter_mut().find(|c| c.id == "demo2") {
                c.access = core_db::AccessMode::Full;
            }
            if let Modal::Diff(d) = &mut s.modal {
                eprintln!("SYNC_PLAN stmts={} destructive={} manual={:?}", d.stmts.len(), d.stmts.iter().filter(|x| x.destructive).count(), d.manual);
                for st in &d.stmts {
                    eprintln!("SYNC_STMT destructive={} {}", st.destructive, st.sql.replace('\n', " "));
                }
                d.confirm = true;
            }
            cx.notify();
        });
        wait(500, cx).await;
        shot("17b-diff-confirm", cx);
        let _ = shell.update(cx, |s, cx| s.run_sync(cx));
        wait(3000, cx).await;
        let _ = shell.update(cx, |s, _| {
            if let Modal::Diff(d) = &s.modal {
                eprintln!("SYNC_AFTER sql={:?} err={:?} running={} confirm={}", d.sql, d.error, d.running, d.confirm);
            }
            eprintln!("SYNC_TOAST {:?} ok={}", s.toast, s.toast_ok);
        });
        shot("17c-diff-synced", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });
        // 多语言错误：英文界面下，过滤框里写分号（被 paging::build 拒绝），结果区应显示英文而不是中文
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.set_lang(Lang::En, cx);
                let ix = s.active;
                s.tabs[ix].filter.update(cx, |f, cx| f.set_value("a = 1; drop table t", w, cx));
                s.requery(ix, cx);
            })
        });
        wait(700, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let e = s.tabs[s.active].error.clone().unwrap_or_default();
            eprintln!("LOC_RAW {:?}", e);
            eprintln!("LOC_EN {:?}", s.loc(&e));
            cx.notify();
        });
        shot("45-error-en", cx);
        // 中文列宽：按显示宽度估，中文内容不应被截成 …
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("select 1 as 序号, '张三丰' as 客户姓名, '北京市海淀区中关村大街一号' as 收货地址, '请尽快发货，谢谢' as 备注, 'a normal english note here' as note", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(1200, cx).await;
        shot("47-cjk-width", cx);
        // 运行中：状态栏应显示已读取的行数和已运行的时长（慢查询，每 20 万个数出一行）
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                let ix = s.active;
                s.tabs[ix].editor.update(cx, |e, cx| e.set_value("with recursive c(x) as (select 1 union all select x+1 from c where x < 80000000) select x from c where x % 100000 = 0", w, cx));
                s.run(false, false, cx);
            })
        });
        wait(3500, cx).await;
        let _ = shell.update(cx, |s, cx| {
            let t = &s.tabs[s.active];
            eprintln!("RUNNING running={} rows={} elapsed={:?}", t.running, t.table.read(cx).delegate().buffer.len(), t.started.map(|x| x.elapsed().as_secs()));
        });
        shot("48-running", cx);
        let _ = shell.update(cx, |s, cx| {
            let ix = s.active;
            s.stop(ix);
            cx.notify();
        });
        wait(1500, cx).await;
        // 连接失败应告诉用户原因（原来只有侧栏一个红点）：去连那个不可达的生产库
        let _ = shell.update(cx, |s, cx| s.connect("prod", cx));
        wait(5000, cx).await;
        let _ = shell.update(cx, |s, _| eprintln!("CONNFAIL toast={:?} ok={}", s.toast.as_ref().map(|t| s.loc(t)), s.toast_ok));
        shot("49-connect-failed", cx);
        // 历史面板：可搜索，每条带「多久以前 · 连接名 · 耗时 · 行数」
        let _ = cx.update_window(window, |_, w, cx| shell.update(cx, |s, cx| s.open_history(w, cx)));
        wait(500, cx).await;
        let _ = shell.update(cx, |s, _| {
            if let Modal::History(h) = &s.modal {
                eprintln!("HIST_ALL {}", h.items.len());
            }
        });
        shot("50-history", cx);
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                if let Modal::History(h) = &s.modal {
                    h.search.update(cx, |i, cx| i.set_value("people", w, cx));
                }
                // set_value 是程序化写入、不触发变更事件；真实键盘输入会触发，这里直接调同一个重新查询的函数
                s.reload_history(cx);
            })
        });
        wait(500, cx).await;
        let _ = shell.update(cx, |s, _| {
            if let Modal::History(h) = &s.modal {
                eprintln!("HIST_SEARCH people -> {} {:?}", h.items.len(), h.items.iter().map(|i| i.sql.lines().next().unwrap_or("").to_string()).collect::<Vec<_>>());
            }
        });
        shot("50b-history-search", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });
        // 侧栏搜索：连接折叠着时，也应搜到它里面（已加载过的）表
        let _ = shell.update(cx, |s, cx| {
            s.search_cache = String::new();
            let all = s.rows().len();
            s.expanded.remove("demo");
            let collapsed_rows = s.rows().iter().filter(|r| !r.is_conn || r.conn == "demo").count();
            let labels = |s: &Shell| s.rows().iter().filter(|r| r.conn == "demo").map(|r| r.label.clone()).collect::<Vec<_>>();
            let before = labels(s);
            s.search_cache = "orders".into();
            let after = labels(s);
            eprintln!("SIDEBAR all={all} collapsed_demo_rows={collapsed_rows} 折叠时无搜索={before:?} 搜 orders={after:?}");
            cx.notify();
        });
        wait(500, cx).await;
        shot("51-sidebar-search", cx);
        let _ = shell.update(cx, |s, cx| {
            s.search_cache = String::new();
            s.expanded.insert("demo".to_string());
            cx.notify();
        });
        // 浅色主题下新弹窗的对比度：错误详情、列弹窗（该结果不是单表，批量设置图标应置灰）
        let _ = cx.update_window(window, |_, w, cx| shell.update(cx, |s, cx| s.set_dark(false, w, cx)));
        wait(500, cx).await;
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::ErrorDetail("duplicate key value violates unique constraint \"orders_customer_id_order_no_key\"\nDETAIL:  Key (customer_id, order_no)=(42, A-1001) already exists.".into());
            cx.notify();
        });
        wait(400, cx).await;
        shot("46-light-error", cx);
        let _ = shell.update(cx, |s, cx| {
            let id = s.tabs[s.active].id;
            s.modal = Modal::Columns { tab: id };
            cx.notify();
        });
        wait(400, cx).await;
        shot("46b-light-columns", cx);
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.modal = Modal::None;
                s.set_dark(true, w, cx);
            })
        });
        wait(400, cx).await;
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.set_lang(Lang::ZhCn, cx);
                let ix = s.active;
                s.tabs[ix].filter.update(cx, |f, cx| f.set_value("", w, cx));
                let e = s.tabs[ix].error.clone().unwrap_or_default();
                eprintln!("LOC_ZH {:?}", s.loc(&e));
                s.tabs[ix].error = None;
            })
        });
        wait(300, cx).await;
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });

        // 2f. 库间传输：demo → demo3（空库），然后在 demo3 里数行数
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.new_tab(Some("demo".into()), "SELECT 1", w, cx);
                s.modal = Modal::Transfer { to: Some("demo3".into()) };
                cx.notify();
            })
        });
        wait(500, cx).await;
        shot("20-transfer-modal", cx);
        let _ = shell.update(cx, |s, cx| s.start_transfer(cx));
        wait(6000, cx).await;
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.new_tab(Some("demo3".into()), "SELECT (SELECT COUNT(*) FROM orders) AS orders, (SELECT COUNT(*) FROM customers) AS customers, (SELECT COUNT(*) FROM people) AS people", w, cx);
                s.run(false, true, cx);
            })
        });
        wait(1500, cx).await;
        shot("21-transferred", cx);

        // 2g. AI：本地假模型服务，走完整流程（提示词里应含当前库的表结构）
        let (port, srv) = {
            use std::io::{Read, Write};
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            let h = std::thread::spawn(move || {
                let (mut st, _) = l.accept().unwrap();
                let (mut buf, mut got) = (vec![0u8; 65536], String::new());
                loop {
                    let n = st.read(&mut buf).unwrap();
                    got.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if let Some(p) = got.find("\r\n\r\n") {
                        let len: usize = got[..p].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                        if got.len() >= p + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                let reply = r#"{"choices":[{"message":{"role":"assistant","content":"好的，下面是查询：\n```sql\nSELECT status, COUNT(*) AS n, ROUND(SUM(amount), 2) AS total\nFROM orders\nWHERE amount > 500\nGROUP BY status\nORDER BY total DESC;\n```\n"}}]}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                st.write_all(resp.as_bytes()).unwrap();
                got
            });
            (port, h)
        };
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.new_tab(Some("demo".into()), "", w, cx);
                s.open_ai(w, cx);
                if let Modal::Ai(a) = &s.modal {
                    a.endpoint.update(cx, |e, cx| e.set_value(format!("http://127.0.0.1:{port}/v1"), w, cx));
                    a.prompt.update(cx, |e, cx| e.set_value("各状态的订单数量和金额合计，只看金额大于 500 的", w, cx));
                }
            })
        });
        wait(500, cx).await;
        shot("22-ai-modal", cx);
        let _ = shell.update(cx, |s, cx| s.run_ai(cx));
        wait(1500, cx).await;
        shot("23-ai-result", cx);
        let request = srv.join().unwrap();
        eprintln!("AI 请求包含表结构：{}", request.contains("orders(") && request.contains("customers("));

        // 2h. DuckDB：直接查询一个 CSV 文件（自动建内存连接并执行）
        let duck_csv = dir.join("sales 2026.csv");
        std::fs::write(&duck_csv, "region,units,price,day\nEast,12,9.5,2026-11-01\nWest,7,12.25,2026-11-02\nEast,30,9.5,2026-11-03\nNorth,4,20,2026-11-03\n").expect("写 CSV");
        let _ = shell.update(cx, |s, cx| {
            s.picked = Some((super::FilePurpose::DuckFile, duck_csv.clone()));
            cx.notify();
        });
        wait(4000, cx).await;
        shot("24-duckdb-file", cx);

        // 3. 弹层
        let _ = cx.update_window(window, |_, w, cx| shell.update(cx, |s, cx| s.open_conn_form(None, w, cx)));
        wait(500, cx).await;
        shot("04-conn-form", cx);
        let _ = cx.update_window(window, |_, w, cx| shell.update(cx, |s, cx| s.open_palette(w, cx)));
        wait(500, cx).await;
        shot("05-palette", cx);
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::Settings;
            cx.notify();
        });
        wait(400, cx).await;
        shot("06-settings", cx);

        // 4. 关弹窗 → 浅色 + 日文（分两步，保证每步都已重绘）
        let _ = shell.update(cx, |s, cx| {
            s.modal = Modal::None;
            cx.notify();
        });
        wait(800, cx).await;
        let _ = cx.update_window(window, |_, w, cx| {
            shell.update(cx, |s, cx| {
                s.set_dark(false, w, cx);
                s.set_lang(Lang::Ja, cx);
            })
        });
        wait(1500, cx).await;
        shot("07-light-ja", cx);

        // 5. 其他主题预设
        let _ = shell.update(cx, |s, cx| {
            s.set_theme("gruvbox", cx);
            s.set_lang(Lang::ZhCn, cx);
        });
        wait(1200, cx).await;
        shot("18-gruvbox", cx);
        let _ = shell.update(cx, |s, cx| {
            s.set_theme("dracula", cx);
            s.modal = Modal::Settings;
            cx.notify();
        });
        wait(1200, cx).await;
        shot("19-settings-dracula", cx);

        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}
