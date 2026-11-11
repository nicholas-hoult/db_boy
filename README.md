# db_boy

Rust + GPUI 原生数据库管理器。目标：启动快、内存低、百万行结果不卡，界面信息密度高且耐看。

## 当前能力（P1）

- 连接：SQLite / PostgreSQL / MySQL；粘贴连接 URL 自动填表；分组色条；访问模式（只读 / 读写 / 完全）；密码存 macOS 钥匙串
- 浏览：连接 → 库/Schema → 表/视图 → 列/索引的懒加载树，搜索过滤
- 查询：多标签 SQL 编辑器（高亮、行号），`⌘↵` 执行当前语句、`⌘⇧↵` 执行全部、`⌘.` 取消；破坏性语句（DROP / 无 WHERE 的 UPDATE、DELETE）二次确认
- 结果：流式读取 + 虚拟滚动网格（上限 100 万行），列宽按样本自适应，表头带类型
- 导出：CSV / TSV / JSON / Markdown / INSERT，写到 `~/Downloads` 或复制到剪贴板（`⌘K` 命令面板）
- 历史、命令面板（`⌘K`）、深色 / 浅色主题
- 多语言：简体中文、English、繁體中文、日本語、Español

路线图与对标见私有仓库文档；功能分期见 `CLAUDE.md`。

## 开发

```bash
cargo run -p db_boy                      # 启动
cargo test --workspace                   # 全部单测
cargo run -p db_boy --features snapshot -- --snapshot <目录>   # 离屏渲染多张 PNG 自查界面
cargo run --release -p drivers --example bench -- 1000000      # 数据层基准
```

PostgreSQL / MySQL 真实服务器测试默认忽略：
`DBBOY_TEST_PG_URL=postgres://… cargo test -p drivers -- --ignored`

`DBBOY_HOME` 可改应用数据目录（默认 `~/Library/Application Support/db_boy`）。

## 许可

字体 JetBrains Mono 使用 SIL OFL 1.1（`crates/app/assets/fonts/OFL.txt`）。
