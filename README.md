# db_boy

Rust + GPUI 原生数据库管理器。目标：启动快、内存低、百万行结果不卡，界面信息密度高且耐看。

## 背景

起因是想要一款**轻量**的桌面数据库管理工具：像 DataGrip 这样的 IDE 功能很全，但体量也大。db_boy 只做常用的那部分，换来启动快、内存低、百万行结果不卡。

## 界面

下面的截图都来自自带的演示库（SQLite），不含真实数据。

![查询：多连接树、SQL 编辑器与结果网格，右下角显示行数与耗时](screenshots/query.jpg)

**结果网格**：点表头排序、过滤栏条件都下推给数据库；右侧是行详情。

![排序与过滤：按 amount 降序，过滤 status = 'paid' AND amount > 900](screenshots/filter.jpg)

**单表结果可以直接改值**：先预览生成的 UPDATE，确认后才执行。

![编辑预览：确认这次修改，显示将执行的 UPDATE 语句](screenshots/edit.jpg)

**导入**：CSV / JSON / Excel，自动推断类型，表不存在时自动创建。

![导入：目标表、前 3 行预览与推断出的列类型](screenshots/import.jpg)

**连接**：粘贴 URL 自动填表；访问模式（只读 / 读写 / 完全权限）、SSL 模式、SSH 隧道、连接色条。

![连接编辑：数据库类型、访问模式、SSL / TLS 与 SSH 隧道](screenshots/connection.jpg)

## 功能

- **引擎**：SQLite · PostgreSQL · MySQL/MariaDB · ClickHouse（HTTP）· Redis · DuckDB（含直接查询 CSV / Parquet / JSON 文件）
- **连接**：粘贴 URL 自动填表；连接色条；访问模式（只读 / 读写 / 完全）+ 破坏性语句二次确认；密码存 macOS 钥匙串；SSH 隧道（调用系统 ssh）；PostgreSQL / MySQL 的 SSL 模式（disable → verify-full，可指定 CA 证书；要求加密的模式不会悄悄退回明文）；断线自动重连（读语句自动重试，写语句修好连接后请确认再执行）；连不上时给出原因和下一步建议；从 DBeaver / DBX 导入
- **浏览**：库 → 表/视图 → 列/索引的懒加载树，搜索过滤；查看 DDL；ER 图；表设计器（改列 / 主键，实时生成 ALTER）；数据概要；数据字典导出
- **结构与数据比对**：两个库的 Schema 对比（以 A 为准改 B，可直接对目标执行：二次确认、受访问模式约束、PostgreSQL / SQLite 在事务里整体回滚）；两张表按主键比数据（可跨连接），生成让目标与源一致的 INSERT / UPDATE / DELETE
- **编辑器**：多标签（右键：关闭 / 关闭其他 / 关闭右侧 / 复制），SQL 语法高亮，表/列/别名补全，格式化，SQL 诊断（多余逗号、未闭合引号括号、`= NULL`、无 WHERE 的 UPDATE / DELETE 等），`:name` 参数，可搜索的历史，Explain（缩进树，标出全表扫描和最贵的一步），打开 .sql；`⌘↵` 执行当前语句、`⌘⇧↵` 全部、`⌘.` 取消
- **结果网格**：流式 + 虚拟滚动（上限 100 万行），运行中显示已读取行数和时长；点表头排序、过滤栏（都下推给数据库）；列隐藏 / 固定、按这一列的值勾选筛选；结果内搜索（`⌘⇧F`）；右侧行详情（二进制显示十六进制，PNG / JPEG / GIF / WebP 直接显示图片）；复制；**单表结果可直接改值——先预览 UPDATE 再确认**；把某一列统一改成一个值（批量设置，实时预览语句，范围算错时拒绝执行）；终止服务器上的会话
- **数据迁移**：导出 CSV / TSV / JSON / Markdown / INSERT / XLSX；导入 CSV / TSV / JSON / Excel（xlsx / xls / ods，多工作表可选，自动推断类型、可自动建表）；整库导出 SQL；复制整库到另一个连接
- **命令行与 AI 接入**：`dbboy query` 与 `dbboy mcp`（MCP stdio 服务，默认只读；权限 = 服务器模式与连接模式中更严的一个）
- **AI**：自然语言生成 SQL（OpenAI 兼容接口，含 Ollama 等本地模型；生成的 SQL 只进新标签页，不自动执行）
- **体验**：命令面板（`⌘K`）；快捷键可在 `keymap.json` 重绑；6 套主题（db_boy 深/浅、Dracula、Tokyo Night、Gruvbox、Catppuccin）；简体中文 / English / 繁體中文 / 日本語 / Español，错误提示也跟随界面语言；较长的错误可点「详情」看全文并复制

## 状态

早期版本（0.1），只在 macOS 上开发和测试。日常使用基本可用，但界面和配置格式还会变。欢迎提 Issue。


## 构建

需要 macOS 和 Rust 1.85 以上（edition 2024）。

```bash
cargo run --release -p db_boy
scripts/bundle.sh        # 打包 .app 与 .dmg
```

## 开发

```bash
cargo run -p db_boy                      # 启动
cargo test --workspace                   # 全部单测
cargo run -p dbboy -- mcp --mode readonly   # MCP 服务（连接取自应用已保存的连接）
scripts/bundle.sh                        # 打包 target/release/db_boy.app 与 db_boy.dmg（含 dbboy 命令行）
cargo run -p db_boy --features snapshot -- --snapshot <目录>   # 离屏渲染多张 PNG 自查界面
cargo run --release -p drivers --example bench -- 1000000      # 数据层基准
```

PostgreSQL / MySQL / Redis 真实服务器测试默认忽略，用环境变量指向你自己的测试库后再跑（**测试会建表、删表，别指向有数据的库**）：
`DBBOY_TEST_PG_URL=postgres://… DBBOY_TEST_MYSQL_URL=mysql://… DBBOY_TEST_REDIS_URL=redis://… cargo test -p drivers -- --ignored`
（MySQL 的 TLS 测试还需要 `DBBOY_TEST_MYSQL_NOSSL_URL`（一台没有 TLS 的 MySQL）和 `DBBOY_TEST_MYSQL_CA`（有 TLS 的那台的 ca.pem）。）
仓库里有手动触发的 GitHub Actions 工作流 `live.yml`，会在云上起好这些数据库并跑全部联调测试。

`DBBOY_HOME` 可改应用数据目录（默认 `~/Library/Application Support/db_boy`）。

## 许可

代码以 MIT 或 Apache-2.0 双协议授权，任选其一（见 `LICENSE-MIT`、`LICENSE-APACHE`）。

字体 JetBrains Mono 使用 SIL OFL 1.1（`crates/app/assets/fonts/OFL.txt`）。
