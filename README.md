# db_boy

Rust + GPUI 原生数据库管理器。目标：启动快、内存低、百万行结果不卡，界面信息密度高且耐看。

## 功能

- **引擎**：SQLite · PostgreSQL · MySQL/MariaDB · ClickHouse（HTTP）· Redis
- **连接**：粘贴 URL 自动填表；连接色条；访问模式（只读 / 读写 / 完全）+ 破坏性语句二次确认；密码存 macOS 钥匙串；SSH 隧道（调用系统 ssh）；从 DBeaver 导入
- **浏览**：库 → 表/视图 → 列/索引的懒加载树，搜索过滤；查看 DDL；ER 图；两个库的 Schema 对比（生成迁移 SQL）
- **编辑器**：多标签，SQL 语法高亮，表/列/别名补全，格式化，Explain，打开 .sql；`⌘↵` 执行当前语句、`⌘⇧↵` 全部、`⌘.` 取消
- **结果网格**：流式 + 虚拟滚动（上限 100 万行）；点表头排序、过滤栏（都下推给数据库）；右侧行详情；复制；**单表结果可直接改值——先预览 UPDATE 再确认**
- **数据迁移**：导出 CSV/TSV/JSON/Markdown/INSERT；导入 CSV/TSV（自动推断类型、可自动建表）；整库导出 SQL；复制整库到另一个连接
- **命令行与 AI 接入**：`dbboy query` 与 `dbboy mcp`（MCP stdio 服务，默认只读；权限 = 服务器模式与连接模式中更严的一个）
- **AI**：自然语言生成 SQL（OpenAI 兼容接口，含 Ollama 等本地模型；生成的 SQL 只进新标签页，不自动执行）
- **体验**：命令面板（`⌘K`）；快捷键可在 `keymap.json` 重绑；6 套主题（db_boy 深/浅、Dracula、Tokyo Night、Gruvbox、Catppuccin）；简体中文 / English / 繁體中文 / 日本語 / Español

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

PostgreSQL / MySQL 真实服务器测试默认忽略：
`DBBOY_TEST_PG_URL=postgres://… cargo test -p drivers -- --ignored`

`DBBOY_HOME` 可改应用数据目录（默认 `~/Library/Application Support/db_boy`）。

## 许可

代码以 MIT 或 Apache-2.0 双协议授权，任选其一（见 `LICENSE-MIT`、`LICENSE-APACHE`）。

字体 JetBrains Mono 使用 SIL OFL 1.1（`crates/app/assets/fonts/OFL.txt`）。
