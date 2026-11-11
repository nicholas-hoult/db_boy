# db_boy

Rust + GPUI（gpui-kit，rev 944803984）原生数据库管理器。文档（对标分析、issue、TRD）在 `private/docs/`（#1）。

## 结构

```
crates/
  sqlkit/   纯函数：URL 解析、语句拆分、语句分类、DML 生成（无 IO）
  core/     Value / ResultBuffer / Driver trait / 导出 / 连接配置
  drivers/  sqlite(rusqlite) · postgres_drv(postgres) · mysql_drv(mysql)，同步驱动
  store/    本地 SQLite：连接、历史、片段、设置；密码走钥匙串
  i18n/     五语言词表；缺键 / 占位符不一致即测试失败
  palette/  配色令牌 + 对比度测试
  app/      GPUI 界面：app.rs 主视图、grid.rs 网格、worker.rs 连接工作线程、theme.rs 主题落地
```

依赖单向：app → store/sqlkit/drivers/i18n/palette → core → sqlkit。

## 约定

- 驱动同步 + 每连接一个工作线程；事件走 mpsc，UI 每 16ms 排空一次。取消走带外手段（PG cancel_token / MySQL KILL QUERY / SQLite interrupt）
- 大结果绝不整表进 UI：`ResultBuffer` 分块存储，网格只渲染可见行
- 新文案：在 `crates/i18n/src/tables.rs` 的五个数组都加一行（测试会查）
- 颜色只从 `cx.theme()` 取，不在视图里写十六进制（连接色条除外，那是用户数据）；改配色先改 `palette` 并保证对比度测试通过
- 图标用 `gpui_kit::assets::IconName`（完整 lucide 目录，main.rs 里启用了 `AllAssets`）；不要用 `component::IconName`（只有 101 个）
- 返回 `impl IntoElement` 的方法若不借用 self/参数，写 `+ use<>`（edition 2024 的生命周期捕获）

## 设计决定（unslop-ui）

参考：DBDelve / TablePlus 的高密度工具型；唯一品牌色琥珀 #F0A030（终端光标 / 磷光屏）；中性色为偏蓝墨黑（深）/ 冷灰（浅），不用奶油 + 衬线 + 鼠尾草绿；
数据与 SQL 用打包的 JetBrains Mono，界面文字用系统字体；空状态左对齐给真实入口，不做居中 hero；标签页用顶部色条。

## 命令

```bash
cargo test --workspace
cargo build -p db_boy
cargo run -p db_boy --features snapshot -- --snapshot <目录>   # 自查截图；DBBOY_HOME 指向临时目录避免污染真实数据
```

## 对标

体验：DBDelve；功能广度：DBX。许可证：只对标功能，不拷贝代码（DBDelve GPL-3.0）。
