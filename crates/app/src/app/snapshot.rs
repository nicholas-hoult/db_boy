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
        "create view big_orders as select * from orders where amount > 900",
        "insert into customers select x, 'Customer ' || x, case x % 4 when 0 then 'CN' when 1 then 'JP' when 2 then 'US' else 'ES' end, x % 5 = 0 from (with recursive c(x) as (select 1 union all select x+1 from c where x<200) select x from c)",
        "insert into orders select x, 1 + x % 200, round((x * 37 % 1000) + 0.5, 2), case x % 3 when 0 then 'paid' when 1 then 'pending' else 'shipped' end, case when x % 7 = 0 then null else 'note ' || x end, '2026-11-' || printf('%02d', 1 + x % 28) from (with recursive c(x) as (select 1 union all select x+1 from c where x<50000) select x from c)",
    ] {
        d.execute(sql, &mut |_| true).expect(sql);
    }
}

pub fn run(dir: PathBuf, window: AnyWindowHandle, shell: Entity<Shell>, cx: &mut gpui_kit::App) {
    cx.spawn(async move |cx| {
        std::fs::create_dir_all(&dir).expect("建不了截图目录");
        let db = dir.join("demo.db").to_string_lossy().to_string();
        make_demo_db(&db);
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
            let mut p = ConnectionConfig::new("prod", "生产 · orders-db", Engine::Postgres);
            p.host = "db.internal".into();
            p.color = 0xF0616D;
            p.access = AccessMode::ReadOnly;
            s.connections.retain(|x| x.id != "demo" && x.id != "prod");
            for c in [c, p] {
                let _ = s.store.save_connection(&c);
                s.connections.push(c);
            }
            s.connect("demo", cx);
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

        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}
