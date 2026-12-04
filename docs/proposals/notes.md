# 方案：通用笔记与需求工作台（`yi-notes`）

[English](notes.en.md)

> 状态：已实现并合入 `main`
> 运行模型与远程控制架构与 [bots.md](../internals/bots.md)（`crates/bots` + `ClientHub` 扩展 + `client.call` / `clientMcp`）保持平行设计。

---

## 1. 背景与定位

用户希望在 Yi Console 中拥有一个**通用、零摩擦的笔记与任务需求记录空间**：平时用于随手记录灵感、技术调研、排障日志与文档，需要推进落地时可按需开启任务状态并一键派发给任意 AI 工具执行，且能与日常使用的 **Obsidian** 知识库无缝互通。

本方案将「笔记（Notes）」作为桌面端统一管理的标准本地 Markdown Vault，并与 Yi Console 的多主机、多工具会话和 `clientMcp` 深度整合，实现「**以笔记为底座、任务按需开启、人机双向闭环**」。

### 核心决策（已确认）

| 决策项 | 确认做法 | 依据与影响 |
|---|---|---|
| 存储与运行位置 | **本机桌面端统一管理**（新增 `crates/notes`，通过 `ClientHub` 扩展运行） | 跨主机天然是一份统一知识库，无需多主机分散同步；手机端/Web 复用既有 `client.call` + `client.event` 远程读写桌面端；任意主机（含 SSH/中继远端）上的 AI 会话复用既有 `clientMcp` 桥接访问 `yi_notes` |
| 文件组织与 Obsidian 互通 | **标准本地 Vault**：人类可读 `.md` 文件名 + 子文件夹树 + 无损 YAML Frontmatter；**P1 即支持挂载已有 Obsidian 目录** | 默认开箱提供 `<app data>/notes/`，同时允许挂载任意本地目录（含现有 Obsidian Vault），外部编辑与 Yi Console 实时双向互通、零数据锁死 |
| `note ↔ session` 关联存储 | **独立侧车 SQLite 索引（`<app data>/notes.db`）**，不写入 `.md` Frontmatter | 保持 `.md` 文件 100% 干净，不把机器 `sessionId` 暴露到 Obsidian Properties 面板或污染 Git diff |
| P1 功能范围 | **完整闭环 + CodeMirror 6 Live Preview 一步到位**：Vault 目录树、每日笔记、可视化 Properties、`[[双链]]` 与反链、文档大纲、任务看板、全局速记、`Ctrl+O` 秒切、交给 AI、`@笔记` 引用、会话笔记抽屉、聊天/审阅转笔记、`yi_notes` MCP | 一次交付完整顺手的桌面笔记与 AI 协作体验，避免半成品过渡态 |
| 移动端入口 | **沿用现有左侧抽屉导航**（与「新建会话」「总览」并列），不新增全局底部导航栏 | 与当前 Android/iOS 交互范式完全一致，不压缩竖屏阅读与对话空间 |

### 非目标（明确不做）
- 不做全局星云关系图谱（Graph View），用清晰的反向链接与出链列表替代。
- 不做无限画布（Canvas）或第三方笔记插件市场。
- 不做复杂公式查询语言（Dataview / Bases Formulas）；复杂聚合交由 AI 通过 MCP 完成。
- 不自研跨桌面云同步服务；由于底层是标准 `.md` 文件夹，天然兼容 Git / Syncthing / iCloud / OneDrive / Obsidian Sync。

---

## 2. 总体架构

```mermaid
flowchart LR
    subgraph Desktop["桌面端 App（yi-client + 扩展）"]
        UI["前端：NotesView / LivePreview / QuickCapture / SessionNotesTab"]
        Hub["ClientHub（CompositeExtension）"]
        Notes["crates/notes（yi-notes 引擎）"]
        Vault["本地 Vault 目录（默认库 / 挂载的 Obsidian 目录）"]
        SideDB["<app data>/notes.db（侧车索引：会话关联/撤销/待确认）"]
        UI <-->|"hubCall / hub-event"| Hub
        Hub <-->|"notes.* / clientMcp(yi_notes)"| Notes
        Notes <-->|"读写 .md / notify 监听"| Vault
        Notes <--> SideDB
    end

    subgraph LocalDaemon["本机 yi-agentd"]
        LD["client.call / client.event / clientMcp"]
    end

    subgraph RemoteHost["任意主机（本机 / SSH / 中继）"]
        RD["yi-agentd"]
        Proxy["yi-agentd client-mcp（yi_notes）"]
        AI["7 款 AI 工具（Claude / Codex / Cursor / Kiro / Qoder / CodeBuddy / Antigravity）"]
        AI <-->|stdio| Proxy <-->|"本机 IPC"| RD
    end

    subgraph Mobile["手机端 / yi-web"]
        MUI["前端：app/src/notes.ts（远程桌面源）"]
    end

    Hub <-->|"local IPC（client.hello）"| LD
    Hub <-->|"SSH / 中继（client.hello）"| RD
    MUI <-->|"clients.list / client.call / client.event"| LD
```

### 模块职责与改动范围

| 模块 | 职责与改动 |
|---|---|
| `crates/client` | 将 [ext.rs](../../crates/client/src/ext.rs) 与 [api.rs](../../crates/client/src/api.rs) 的单 `Extension` 升级为可组合的**多扩展注册**（`add_extension` / `ExtensionRegistry`），`yi-bots` 与 `yi-notes` 共享同一个 `<app data>/client-id` 与 `client.hello` 身份，按 `handles(cmd)` 和 `client_mcp` 的 `server` 名精确分发，`observe` 与 `host_status` 广播给全部扩展 |
| `crates/notes`（新增） | 独立 Rust crate `yi-notes`：Vault 管理与目录监听、无损 YAML Frontmatter 与 Markdown 解析、CJK 全文检索与 `[[双链]]`/反链索引、SQLite 侧车库（`notes.db`）、附件存储、`notes.*` 命令处理器、以及 `yi_notes` 2-tool MCP 服务 |
| `crates/yi-agentd` | 极小改动：① [clientmcp.rs](../../crates/yi-agentd/src/clientmcp.rs) 的 `remote_call` 允许前缀新增 `"notes."`；② [adapters/acp/mod.rs](../../crates/yi-agentd/src/adapters/acp/mod.rs) 将 `spec.allow_mcp`（如 `yi_notes`）同步加入 Kiro `--trust-tools` 与 ACP `gateway_tool` 预授权（`claude.rs` 已有 `allow_mcp` 循环） |
| `app/src-tauri` & `crates/web` | 桌面端 `#[cfg(desktop)]` 在启动 `yi-bots` 旁并行启动 `yi_notes::start`；`yi-web` 默认启用 `yi-notes`（支持 `--data` 隔离），方便本地开发与 Windows Playwright E2E 测试 |
| `app/src` | 新增 `notes.ts`、`components/notes/`（工作台、CodeMirror 6 Live Preview、Properties、看板、Inspector、速记、Quick Switcher、会话笔记抽屉）、扩展 `contextRefs.ts` / `Composer.tsx` / `NewSession.tsx` / `ChatView.tsx` / `ReviewTab.tsx` / `Sidebar.tsx` / `styles/notes.css` / 双语 `locales/{en,zh}/notes.json` |

---

## 3. 存储、Vault 与 Obsidian 互通设计

### 3.1 Vault 目录与安全边界
- **默认内置库**：`<app data>/notes/`，首次启动自动创建并可带一篇极简欢迎/快捷键说明笔记。
- **挂载外部 Vault（P1 支持）**：用户可在「笔记库切换器 → 挂载本地目录」选择任意本机文件夹（例如已有 Obsidian Vault 根目录）。每个 Vault 在 `notes.db` 记录 `{ id, name, rootPath, isDefault, dailyFolder, attachmentFolder, createdAt }`。
- **路径安全校验（铁律）**：
  - 所有笔记相对路径统一使用 `/` 分隔，禁止绝对路径、`..` 与空段；
  - 每次读写前对目标路径执行规范化校验，确保解析符号链接后仍严格位于对应 `vault.rootPath` 内，拒绝任何目录逃逸；
  - 忽略隐藏系统目录（`.git`、`.obsidian`、`.trash`、`.yi-notes`、`node_modules`），但在挂载 Obsidian Vault 时会**只读检测** `.obsidian/app.json` 中的 `attachmentFolderPath` 与 `.obsidian/daily-notes.json` 中的 `folder`/`format` 作为默认偏好；
  - 自动清洗非法文件名字符（Windows 禁止 `<>:"/\|?*` 及尾随点/空格），并在大小写不敏感文件系统（Windows / macOS）下正确处理仅大小写变化的重命名。

### 3.2 无损 YAML Frontmatter 与 Markdown 约定
```yaml
---
status: in_progress        # 可选：省略表示纯笔记 | todo | in_progress | in_review | done | archived
priority: high             # 可选：low | medium | high
project: yi-console        # 可选：关联项目名或路径标识（自由文本）
tags:
  - 需求
  - 产品
due: 2026-12-10            # 可选：YYYY-MM-DD
pinned: true               # 可选：置顶标记
# 用户或 Obsidian 添加的任意其他自定义属性均原样保留
---
```
- **无损局部回写**：编辑 Properties 时只更新发生变化的字段，保留原文件中所有未知自定义属性、字段顺序以及正文内容；原文件没有 Frontmatter 且未修改属性时，不强行插入空 `---` 块。
- **乐观并发保护**：每次打开笔记记录 `mtimeMs` + `sha256`（`etag`）。保存时若磁盘文件已被外部软件（如 Obsidian）修改，返回冲突错误码 `notes.conflict` 与磁盘最新版本，前端提示「保留我的版本 / 加载外部版本 / 另存副本」，绝不静默覆盖。
- **实时文件监听**：对每个已启用 Vault 启动防抖（250 ms）文件系统 watcher（`notify` crate），外部新增/编辑/重命名/删除 `.md` 文件自动增量刷新内存索引，并通过 `ClientHub::emit_event` 推送 `notes.changed`。
- **软删除回收站**：删除笔记默认移至 `<vault>/.trash/`（兼容 Obsidian 回收站习惯），支持从界面一键还原；清空回收站或超过 30 天后物理删除。

### 3.3 侧车数据库（`<app data>/notes.db`）
完全独立于 `.md` 文件，避免任何机器元信息污染用户知识库：

```sql
-- 已注册的笔记库
CREATE TABLE vaults (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  root_path TEXT NOT NULL UNIQUE,
  is_default INTEGER NOT NULL DEFAULT 0,
  daily_folder TEXT NOT NULL DEFAULT 'Daily',
  daily_format TEXT NOT NULL DEFAULT 'YYYY-MM-DD',
  attachment_folder TEXT NOT NULL DEFAULT 'attachments',
  created_at INTEGER NOT NULL
);

-- 笔记 ↔ AI 会话（1:N，多主机统一记录）
CREATE TABLE note_sessions (
  id TEXT PRIMARY KEY,
  vault_id TEXT NOT NULL,
  rel_path TEXT NOT NULL,           -- Vault 内相对路径，如 "yi-console/通用笔记 Spec.md"
  host_id TEXT NOT NULL,            -- 桌面端视角的 hostId（手机端经 mapHost/unmapHost 映射）
  session_id TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT '',    -- 可选："research" | "implement" | "review" | "ref"
  title_snapshot TEXT NOT NULL DEFAULT '',
  tool_snapshot TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  UNIQUE(vault_id, rel_path, host_id, session_id)
);

-- 变更前快照（支持 AI 写入及误删 1-click Undo，保留最近 200 条）
CREATE TABLE history (
  undo_id TEXT PRIMARY KEY,
  vault_id TEXT NOT NULL,
  kind TEXT NOT NULL,               -- "create" | "overwrite" | "delete" | "rename"
  rel_path TEXT NOT NULL,
  from_path TEXT,
  before_raw TEXT,
  after_raw TEXT,
  actor TEXT NOT NULL,              -- "user" | "ai:<host>:<session>"
  created_at INTEGER NOT NULL
);

-- writePolicy == "confirm" 时 AI 提议的待审核变更
CREATE TABLE pending_writes (
  pending_id TEXT PRIMARY KEY,
  vault_id TEXT NOT NULL,
  op TEXT NOT NULL,                 -- "create" | "update" | "append" | "toggle_check" | "delete"
  rel_path TEXT NOT NULL,
  proposed_raw TEXT,
  summary TEXT NOT NULL,
  host_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

-- 轻量设置（KV：mcpEnabled, writePolicy, activeVaultId, savedViews, lastProjectByVault 等）
CREATE TABLE kv (
  k TEXT PRIMARY KEY,
  v TEXT NOT NULL
);
```

- **重命名联动**：在 Yi Console 内重命名或移动笔记时，在事务中同步更新 `note_sessions.rel_path`，并按选项自动重写同 Vault 内指向它的 `[[wikilink]]`。
- **会话删除联动**：`yi-notes` 在 `Extension::observe` 监听 `session.removed`，自动清理已删会话的失效关联（或在设置允许时标记为已归档快照）。

### 3.4 内存索引：全文搜索、`[[双链]]`、反向链接与大纲
每个 Vault 启动时建立轻量内存索引（千篇级 `.md` 冷启动 < 50 ms）：
- **条目元数据**：`relPath`、`title`（文件名去 `.md`）、`excerpt`（去除 Frontmatter 后的前 160 字）、`properties`（parsed YAML map）、`status`、`priority`、`project`、`pinned`、`tags`（Frontmatter + 正文 `#tag` 去重）、`checksDone` / `checksTotal`、`updatedAt`、`etag`；
- **出链与反向链接**：解析 `[[target]]`、`[[target|alias]]`、`[[target#heading]]`（跳过代码块与行内代码），按 Obsidian 习惯支持短名优先匹配与相对路径匹配，构建反向映射 `target -> Vec<{ sourcePath, line, snippet }>`；
- **文档大纲**：提取 ATX 标题 `H1..H6` 及行号；
- **检索引擎**：复用与 `yi_memory` 一致的 CJK bigram + ASCII token 加权打分（`title` > `tags` > `properties` > `body`）。

---

## 4. 协议与 MCP 接口设计

### 4.1 前端命令（`ClientHub` 扩展，`client.call` 远程透明可用）

全部遵循 `notes.*` 前缀；移动端通过 `clients.list` 发现桌面源并用 `client.call { clientId, cmd, args }` 调用（与 `app/src/bots.ts` 的 `botCall` 完全对称）：

| 命令 | 关键参数 | 返回 / 行为 |
|---|---|---|
| `notes.bootstrap` | `{}` | 返回 `{ vaults, activeVaultId, settings, counts, pendingCount }`（前端首次打开一次拉齐） |
| `notes.vaults.add` | `{ name, rootPath }` | 校验目录存在且可读，自动探测 `.obsidian` 偏好并建立索引 |
| `notes.vaults.remove` | `{ vaultId }` | 仅解除挂载（不删磁盘文件），默认库不可移除 |
| `notes.vaults.pickDir` | `{}` | 桌面端打开原生目录选择框（移动端不显示） |
| `notes.list` | `{ vaultId, folder?, status?, tag?, project?, pinnedOnly?, trash?, sort? }` | 返回笔记元数据列表 + 文件夹树 + 统计标签/项目计数 + 各笔记关联会话摘要 |
| `notes.get` | `{ vaultId, path }` | 返回 `{ meta, raw, body, properties, outline, outlinks, backlinks, sessions, etag }` |
| `notes.save` | `{ vaultId, path, raw?, body?, properties?, expectedEtag? }` | 乐观并发保存，支持整文或属性无损合并，推送 `notes.changed` |
| `notes.create` | `{ vaultId, folder?, title, body?, properties?, openIfExists? }` | 清洗文件名并自动避重，返回新建笔记详情 |
| `notes.daily` | `{ vaultId, date? }` | 打开或按模板创建今日笔记（如 `Daily/2026-12-04.md`） |
| `notes.rename` | `{ vaultId, fromPath, toPath, updateLinks? }` | 移动/重命名文件，同步侧车会话关联并可选重写同库 `[[双链]]` |
| `notes.delete` | `{ vaultId, path, permanent? }` | 默认移入 `.trash/`，记入撤销快照；`permanent: true` 彻底删除 |
| `notes.restore` | `{ vaultId, trashPath }` | 从 `.trash/` 还原（冲突时自动加后缀） |
| `notes.toggleCheck` | `{ vaultId, path, line, checked, expectedEtag? }` | 精准切换指定行 `- [ ]` / `- [x]`，无需前端整文重传 |
| `notes.search` | `{ vaultId?, query, limit? }` | 跨 Vault 或单 Vault 的 CJK + ASCII 全文/标题/标签检索 |
| `notes.uploadAsset` | `{ vaultId, notePath?, filename, dataBase64, mimeType }` | 校验真实图片/文件头与大小上限（默认 15 MiB），落盘到 Vault 附件目录并返回相对引用路径 |
| `notes.asset` | `{ vaultId, relPath }` | 读取 Vault 内图片/附件（严格路径边界 + `image` MIME 校验），供桌面/手机安全预览 |
| `notes.links.list` | `{ hostId?, sessionId?, vaultId?, path? }` | 按会话查关联笔记，或按笔记查关联会话 |
| `notes.links.add` / `remove` | `{ vaultId, path, hostId, sessionId, role? }` | 维护 `note_sessions` 侧车关联，推送 `notes.changed` |
| `notes.undo` | `{ undoId }` | 校验 `after_raw` 未被后续改动冲突后回滚 |
| `notes.resolvePending` | `{ pendingId, approve, editedRaw? }` | 批准或拒绝 `writePolicy == "confirm"` 下 AI 提议的笔记变更 |
| `notes.settings.set` | `{ mcpEnabled?, writePolicy?, activeVaultId?, savedViews? }` | 更新全局笔记设置 |

**实时广播事件（`ClientHub::emit_event` → 同步转发 `client.event`）**：
- `notes.changed`: `{ kind: "note" | "vault" | "links" | "pending" | "settings", vaultId?, path? }`
- `notes.activity`: `{ hostId, sessionId, action: "created" | "updated" | "deleted" | "pending_write", vaultId, path, title, summary, undoId?, pendingId? }`（用于在聊天时间线即时渲染轻量变更卡片）

### 4.2 AI 工具访问：`yi_notes` Client MCP（2-Tool 渐进披露）
为所有 7 款结构化 AI 工具提供统一的桌面笔记库访问能力（无论会话跑在本机还是远程 SSH/中继服务器）：
- **挂载机制**：
  - 当桌面端启用 `settings.mcpEnabled`（默认 `true`）且创建非 Bot、非只读审阅的结构化 AI 会话时，通过 `CreateParams.client_mcp` 附带 `yi_notes` 配置（`clientId` 为桌面端 ID，`tools` 严格只暴露 2 个工具：`notes_guide` 与 `notes_call`，`offline` 配置友好提示“桌面端未在线，暂无法读写统一笔记库”）；
  - 当用户把一篇笔记链接到一个尚未挂载 `yi_notes` 的已有会话时，按需调用 `session.setClientMcp` 补挂；
  - 兼容旧版 daemon（若 `client_mcp` 校验失败或不可用，优雅降级不影响会话创建）。
- **工具动作集**：
  - `notes_guide(topic?, action?)`：按需返回分组文档与参数 schema，保持系统提示零膨胀；
  - `notes_call(action, args)`：
    - 只读：`list`、`get`（支持 `includeBacklinks: true` 与 `followLinksDepth: 1`，让 AI 一次读到笔记及直接引用的双链摘要！）、`search`、`daily`、`vaults`；
    - 写入：`create`、`update`、`append`、`toggle_check`、`link_session`、`delete`、`undo`。
- **安全护栏（与 `yi_memory` 对齐）**：
  - `writePolicy`: `direct`（默认，直接落盘 + 写 `history` 快照 + 推 `notes.activity` 撤销卡片）/ `confirm`（入 `pending_writes` 等用户确认）/ `readonly`（隐藏并拒绝全部写动作）；
  - 写入执行 `detect_secret` 检测，拒绝包含私钥/API Key/Token/JWT/硬编码密码的内容；
  - 会话处于 `plan` 模式或只读审阅会话时自动拒绝写动作；
  - `serve_conn` 既有保护已阻止 AI 子进程冒充桌面端调用 `client.call` / `client.hello`。

---

## 5. 前端交互与 CodeMirror 6 Live Preview 设计

### 5.1 导航与布局
- **侧边栏（[Sidebar.tsx](../../app/src/components/Sidebar.tsx)）**：顶部导航按顺序为「新建会话」「总览」「**笔记**」（显示当前 Vault 的待办/进行中数量，为 0 时隐藏；移动端直接复用同一侧边抽屉，不新增底栏）。
- **路由（[store.ts](../../app/src/store.ts)）**：`View` 新增 `{ kind: 'notes'; vaultId?: string; path?: string; src?: string }`。
- **笔记工作台（`app/src/components/notes/NotesView.tsx`）**：
  - **桌面宽屏（`> 1100px`）**：三段式自适应布局
    1. **左栏（246px，可折叠）**：Vault 切换器（支持一键挂载 Obsidian 目录）+ 快捷入口（`今日笔记` / `全部笔记` / `属性看板` / `置顶` / `回收站`）+ 可折叠文件夹树与标签云；
    2. **中栏（弹性主区）**：面包屑路径 + 视图切换（`笔记` / `看板`）+ 顶部**「交给 AI 执行 ▾」**主按钮 + 可折叠 `PropertiesPanel` + **CodeMirror 6 Live Preview 编辑器**；
    3. **右栏（280px，可一键收起）**：`NoteInspector`（`关联会话` 实时卡片 + `反向链接 Backlinks` + `文档大纲 Outline`）；
  - **中屏（`761px–1100px`）**：右栏默认折叠为顶部切换按钮；
  - **窄屏 / 手机端（`<= 760px`）**：列表页 → 点击进入全文编辑/阅读页（带返回栏与 `useBack` 注册），右下角悬浮 `+ 速记` 按钮；离线时友好提示“请保持已配对桌面端在线以访问笔记库”。

### 5.2 CodeMirror 6 Live Preview 详细实现（`app/src/components/notes/livePreview.ts`）
直接基于仓库已安装的 `@codemirror/view`、`@codemirror/state`、`@codemirror/language`、`@codemirror/autocomplete` + 新增 `@codemirror/lang-markdown`（仅增 1 个轻量官方包，与现有 CodeMirror 6 版本完全对齐，无 CSP 问题）：

1. **核心机制**：
   - 使用 `StateField` / `ViewPlugin` 遍历可视区（`view.visibleRanges`，保证大文档 60fps 流畅）的 Markdown Lezer 语法树 + 轻量正则扫描 `[[wikilink]]` 与 `#tag`；
   - **活跃行判定**：检查光标/选区（`state.selection.ranges`）是否与某语法节点所在行重叠——
     - **非活跃行**：用 `Decoration.replace` 隐藏语法定界符（`# `、`**`、`*`、`~~`、`` ` ``、`>`、`[[` / `]]`），用 `Decoration.mark` 赋予排版样式，用 `WidgetType` 渲染可交互元素：
       - `- [ ]` / `- [x]` → 可点击复选框 Widget（点击直接派发 transaction 改文本，同步触发防抖保存）；
       - `[[target|alias]]` → 可点击双链胶囊 Widget（点击跳转，未创建笔记显示虚线样式点击即建，悬停显示摘要预览）；
       - `![alt](path)` / `![[image.png]]` → 异步经 `notes.asset` 加载的圆角图片缩略预览 Widget（严格遵守 CSP，仅通过 `blob:` / `data:` 呈现，不主动加载外部 http 图片）；
       - `---` 水平线、围栏代码语言头、以及（非活跃光标时）折叠块级预览：复用现有 [mermaid.ts](../../app/src/mermaid.ts) 与 [math.ts](../../app/src/math.ts) 渲染 Mermaid 图与 `$$...$$` 数学公式！
     - **活跃行（光标所在行）**：自动撤除该行语法隐藏，清晰露出原始 Markdown 标记（保留温和语法高亮），编辑零干扰、零错位！
2. **IME 中文输入法保护**：
   - 监听 `compositionstart` / `compositionend`（兼容 macOS WebKit `keyCode === 229` 规则，参见 [frontend-ui.md](../internals/frontend-ui.md)），在 IME 组合输入期间冻结当前行装饰替换，杜绝中文候选词跳光标或吞字。
3. **编辑模式切换与大文件降级**：
   - 编辑器右上角提供三态轻切换：`实时预览（默认）` / `纯源码` / `只读阅读`；
   - 文档超过 `120 KB` 时自动切至纯源码并提示，确保大文档编辑流畅。
4. **双链 & 标签自动补全**：
   - 借助 `@codemirror/autocomplete`，输入 `[[` 实时模糊搜索当前 Vault 所有笔记（含拼音/中文子串匹配），输入 `#` 补全已有标签。
5. **剪贴板贴图**：
   - 监听编辑器 `paste` / `drop` 事件，检测到图片文件时调用 `notes.uploadAsset` 存入 Vault 附件目录，并在光标处插入 `![](attachments/xxx.png)`（若挂载的 Obsidian Vault 配置了附件目录，则使用该目录）。

### 5.3 任务看板视图（`NotesKanban.tsx`）
- 笔记页顶部一键切换「笔记 / 看板」；
- 仅聚合包含有效 `status`（`todo` / `in_progress` / `in_review` / `done`）的笔记，无 `status` 的纯笔记保持安静不干扰；
- 支持按项目、标签、优先级筛选；
- 卡片展示标题、项目、优先级、复选框进度条、关联会话实时运行态徽章与一键「交给 AI」按钮；
- 拖拽卡片跨列流转时调用 `notes.save` 无损更新 Frontmatter `status`；点击卡片可展开右侧编辑抽屉或切回编辑视图。

### 5.4 与会话、审阅的 5 条核心闭环
1. **笔记 → 一键交给 AI 执行**：
   - 点击笔记顶部「交给 AI 执行 ▾」，菜单提供：
     - 「新建会话执行」（跳转 `NewSession`，自动预填归属项目目录、默认开启隔离 Worktree、将笔记正文与图片作为 `ContextRef(kind: 'note')` 预置到输入框；创建会话后自动写入 `note_sessions` 关联，并提示/自动将无状态或 `todo` 笔记切为 `in_progress`）；
     - 「先进入 Plan 模式调研」（同上，自动选中 Plan 权限模式）；
     - 「发送到已有会话」（通过 `openMenu` 选择最近活跃会话，将笔记作为 `@笔记` 引用插入该会话 Composer）。
2. **会话 Composer `@笔记` 引用**：
   - 扩展 [contextRefs.ts](../../app/src/contextRefs.ts)：`ContextRefKind` 新增 `'note'`，序列化为 `<yi-context kind="note" vault="..." path="..." title="...">...</yi-context>`，并在 [ContextRefBar.tsx](../../app/src/components/ContextRefBar.tsx) 与 `ChatView` 渲染紧凑蓝色笔记胶囊；
   - 在 [Composer.tsx](../../app/src/components/Composer.tsx) 的 `@` 补全菜单中合并检索本地/桌面笔记（排在明确分组下），选择后以 pill 挂到输入框上方，发送时自动建立 `note_sessions` 关联。
3. **会话内「关联笔记」右侧抽屉（`SessionNotesTab.tsx`）**：
   - 在会话页右侧工作区（与「文件」「改动」「AI 审阅」并列）增加「笔记」Tab，且在会话标题栏有绑定笔记时显示轻量药丸快捷入口；
   - 支持直接勾选验收复选框、修改笔记状态（如「标记待验收 / 已完成」）、一键「打开完整笔记」、或把选中段落「发送到当前对话」。
4. **聊天消息 & AI 代码审阅 → 一键存为笔记**：
   - `ChatView.tsx` 消息操作栏新增「存为笔记」与「追加到关联笔记」；
   - [ReviewTab.tsx](../../app/src/components/ReviewTab.tsx) 与 [ReviewInlineWidget.tsx](../../app/src/components/ReviewInlineWidget.tsx) 的每条审阅发现新增「记为待办笔记」，自动写入 `status: todo`、`tags: [review]` 及文件路径/行号/问题描述/修复建议。
5. **全局快捷键**：
   - `Ctrl/Cmd + Shift + N`：任意页面唤起 `QuickCaptureModal` 速记浮层（支持粘贴截图、选目录/项目、勾选「设为待办」、`Ctrl+Enter` 保存 / `Ctrl+Shift+Enter` 保存并交给 AI）；
   - `Ctrl/Cmd + O`（在笔记页，以及 Command Palette）：唤起 `NoteQuickSwitcher` 秒切笔记，输入不存在的名称回车即新建。

---

## 6. 兼容性、安全与边界条件

- **双暗色主题与样式层规范**：新增 `app/src/styles/notes.css` 并在 `app/src/styles.css` 按层引入；所有暗色覆盖严格双写（`@media (prefers-color-scheme: dark)` 与 `:root[data-theme='dark']`），确保 `app/tests/styles-layers.test.mjs` 通过。
- **CSP 合规**：不引入 inline script、eval、Worker 或远程脚本；图片附件统一经 `notes.asset` 转 `blob:`/`data:` URL，完全符合 `tauri.conf.json` 与 `yi-web` 既有 CSP。
- **Android 返回键**：`QuickCaptureModal`、`NoteQuickSwitcher`、Vault 管理弹窗、移动端笔记详情/筛选抽屉全部注册 `useBack(active, close)`；所有弹框和右键菜单均使用 `Overlay.tsx` 的 `askText` / `askConfirm` / `openMenu`。
- **中英文国际化**：新增 `app/src/locales/{en,zh}/notes.json`，后端错误通过 `ErrorDetail` 键映射到 `errors.json`，全量通过 `npm run i18n:check`。
- **旧版 daemon / 离线降级**：
  - 连接旧版 `yi-agentd`（尚不支持 `client.call` 放行 `notes.`）时：本机桌面端所有本地笔记与 `@笔记` 引用完全正常工作，仅手机端远程控制给出明确的版本升级提示；
  - 桌面端关闭时：远程主机上已挂载 `yi_notes` 的 AI 会话调用工具会收到清晰的离线提示，不会卡死或崩溃。

---

## 7. 实施拆分与验证计划

### 分步开发节奏
1. **里程碑 1（后端基座与扩展框架）**：
   - `crates/client`: 多扩展注册 `ExtensionRegistry` + 单元测试；
   - `crates/notes`: 完整实现 Vault 管理、路径防逃逸、无损 YAML Frontmatter、Markdown 复选框/`[[双链]]`/反链/大纲解析、CJK 检索、`notify` 监听、`notes.db` 侧车库、附件读写、`notes.*` 命令与 `yi_notes` MCP 2-tool 网关；
   - `crates/yi-agentd`: `clientmcp.rs` 放行 `"notes."`、`acp/mod.rs` 预授权 `allow_mcp`；
   - `app/src-tauri` 与 `crates/web` 接入 `yi_notes::start`。
2. **里程碑 2（笔记工作台与 CodeMirror 6 Live Preview）**：
   - `app/src/notes.ts`（含桌面直连与远程 `client.call` 源抽象）；
   - `NotesView.tsx`、`PropertiesPanel.tsx`、`NoteEditor.tsx` + `livePreview.ts`（Live Preview + IME 保护 + `[[` / `#` 补全 + 贴图）、`NoteInspector.tsx`、`NotesKanban.tsx`、`QuickCaptureModal.tsx`、`NoteQuickSwitcher.tsx`；
   - `Sidebar.tsx` 导航入口（桌面 + 移动抽屉）、`styles/notes.css`、`locales/{en,zh}/notes.json`。
3. **里程碑 3（AI 会话双向闭环）**：
   - `contextRefs.ts` / `ContextRefBar.tsx` / `Composer.tsx` 支持 `@笔记` 与 `<yi-context kind="note">`；
   - `NewSession.tsx` 支持「从笔记交给 AI 执行」并自动建立 `note_sessions` 关联与挂载 `yi_notes` `clientMcp`；
   - `SessionNotesTab.tsx`（会话右侧「笔记」抽屉 + 会话头关联胶囊）；
   - `ChatView.tsx`（存为笔记、追加笔记、`yi_notes` 时间线撤销/确认卡片）与 `ReviewTab.tsx` / `ReviewInlineWidget.tsx`（审阅转待办笔记）。
4. **里程碑 4（测试、文档与端到端验收）**：
   - Rust 单元测试：`cargo test -p yi-notes -p yi-client -p yi-agentd`（覆盖无损 YAML 回写、路径逃逸拒绝、并发冲突检测、双链/反链与重命名重写、侧车会话关联、MCP `direct/confirm/readonly` + `detect_secret`）；
   - 前端静态检查与单测：`npm run i18n:check && npm test && npm run build`；
   - Windows 构建与 Playwright E2E 验证（在 `D:\agent-build` 增量同步并及时清理）：
     - 完整走通：挂载外部目录（模拟 Obsidian Vault）→ 外部编辑实时同步 → Live Preview 编辑与中文 IME 输入 → 勾选复选框 → `[[双链]]` 跳转与反链 → 切看板拖拽状态 → 全局 `Ctrl+Shift+N` 速记 → 交给 AI 执行并验证 `@笔记` 与关联会话 → 移动端 390px 抽屉与单栏适配 → 浅色/深色主题视觉截图验收；
   - 补齐 `docs/internals/notes.md` 与 `AGENTS.md` 索引条目。
