# 方案：笔记支持 `.ipynb` 渲染编辑与 AI 制品平台化（`yi-notes`）

[English](notes-ipynb-artifacts.en.md)

> 状态：已定稿（v2，已吸收全部 2 轮架构评审意见），进入分阶段实施
> 关联基础架构：[notes.md](notes.md)、[docs/internals/notes.md](../internals/notes.md)、[docs/internals/frontend-ui.md](../internals/frontend-ui.md)

---

## 1. 背景与核心目标

当前 Yi Console 笔记（`yi-notes`）仅支持 `.md` 文档，且普通 AI 会话虽挂载了 `yi_notes` Client MCP，但缺乏统一的制品（Artifact）引导与聊天内直达跳转能力，导致各 AI Agent 仍各自把长篇调研、计划书、设计文档写进私有目录（如 `~/.claude/plans`、会话 brain 目录等），无法在统一知识库中沉淀与回看。

本方案一次性打通三条主线：
1. **`.ipynb` 全能力渲染与编辑（对齐 VS Code 官方 Jupyter 插件力度）**：`yi-notes` 从纯 `.md` 扩展为同时支持 `.md` 与 `.ipynb`，独立封装的 Notebook 引擎同时复用到 **Notes 工作台**、**Session 右侧面板**与 **FilePanel 代码仓预览**。
2. **平台笔记替代 Agent 内置 Artifact（对齐主流 Agent 最佳实践）**：面向全量结构化 AI 会话通过通用的 `ClientMcp.instructions` 机制统一引导将面向用户交付的长文/方案/分析报告存入平台笔记库，支持 `plan` 模式细粒度放行、原地迭代演进与 `confirm` 完整闭环。
3. **聊天链接右侧优先分屏 + 一键进笔记**：定义跨主机稳定的 `yi-note://` 协议，复用 `SessionView` 统一右侧工作台 `FilePanel` 新增 `note:` 虚拟 Tab，点击链接或持久化 Artifact 卡片默认右侧打开、支持实时同步与审批，顶部常驻**「在笔记工作台打开」**按钮一键跳完整工作台（压栈可返回）。

### 确认的产品决策

| 决策项 | 确认做法 |
| --- | --- |
| `.ipynb` 支持力度 | **对齐 VS Code 官方 Jupyter 插件**（Built-in Notebook Editor + `ms-toolsai.jupyter-renderers` 渲染与 Cell 编辑能力；内核执行留给终端/AI 会话） |
| 聊天点击笔记链接默认行为 | **优先在 Session 右侧分屏打开**（复用 `FilePanel` `note:` 虚拟 Tab），顶部提供**「在笔记工作台打开」**按钮；`Ctrl/Cmd + Click` 或非会话视图直接跳完整笔记页 |
| `plan` 模式权限 | **允许创建/迭代本会话产出的 Artifact 笔记**（`ArtifactsOnly` 档位：严格限定在 `artifactFolder` 内且只能修改本会话关联制品；`writePolicy == "readonly"` 与 `readOnlyReview == true` 优先级永远最高） |
| AI 制品归档规范 | **对齐各大 Agent 共识**：默认不污染 Git 仓库，按项目自动归类至 `<artifactVault>/AI Artifacts/<project>/`（可读标题文件名 + 简洁 Frontmatter + `notes.db` 侧车会话绑定与历史版本），支持配置自定义 Vault/目录/分组方式 |

---

## 2. 总体架构

```mermaid
flowchart LR
    subgraph Agent["AI Agent (本地 / SSH / 中继远端)"]
        Prompt["System Prompt / ACP system-reminder<br/>仅顶层普通 AI 会话注入 · 不进 launch_fingerprint"]
        Tool["yi_notes MCP<br/>create_artifact / patch_text / create_notebook"]
        Reply["回复中输出规范链接<br/>[标题](yi-note://vault/path#anchor)"]
    end

    subgraph Daemon["yi-agentd"]
        Proxy["client-mcp proxy<br/>透传 permissionMode / readOnlyReview / cwd / projectName(cached)"]
        FsNb["fs.readNotebook / Output / writeNotebook<br/>仓库 .ipynb 专用通道 (outputRef 剥离)"]
    end

    subgraph Desktop["桌面端 / yi-web (ClientHub)"]
        Notes["crates/notes (yi-notes)<br/>.md + .ipynb 读写 / 瘦身索引 / outputRef 懒加载与无损回填"]
        Preview["crates/client/preview.rs + api.rs<br/>preview.inline + 独立常驻只读沙箱壳页路由"]
        DB[("notes.db 侧车库<br/>note_sessions / history / pending_writes(+linkRole,docKind)")]
    end

    subgraph UI["前端 App (桌面 / Web / 手机远程)"]
        Chat["ChatMarkdown + ChatView<br/>a.md-note 芯片 + 持久化 Artifact 卡片"]
        RightPane["SessionView 右侧 FilePanel<br/>note: 虚拟 Tab (优先打开 + 锚点复用)"]
        Workspace["NotesView 完整笔记工作台<br/>(按钮一键跳转 + 支持返回)"]
        NB["公共 Notebook 引擎 (app/src/components/notebook/)<br/>单 CM6 活跃实例 + 12+ MIME 渲染器"]
    end

    Prompt --> Tool --> Proxy --> Notes
    Notes <--> DB
    Notes -- "顶部紧凑摘要 + noteUrl/markdownLink" --> Reply
    Reply --> Chat
    Chat -- "默认单击" --> RightPane
    RightPane -- "点击「在笔记工作台打开」" --> Workspace
    RightPane --> NB
    Workspace --> NB
    FsNb --> NB
    NB -- "交互模式: 常驻壳页 + postMessage(spec)" --> Preview
```

---

## 3. 模块一：`.ipynb` 全能力渲染与编辑（对齐 VS Code 官方插件）

### 3.1 VS Code 官方能力对标矩阵

| 维度 | VS Code 官方力度 | 本方案设计 |
| --- | --- | --- |
| **格式规范** | nbformat v4.0–v4.5（含 cell `id`、`attachments`、未知 `metadata`）+ v3 兼容 | 完整解析 nbformat v4（兼容 v3 只读转换）；统一归一化 `source`/`text`/`data[mime]` 的 `string \| string[]`；新增 Cell 生成 nbformat 4.5 合法唯一 `id`（`[a-zA-Z0-9-_]{1,64}`）；保存无损保留未知顶层与 Cell `metadata` |
| **Cell 类型与性能** | `markdown` / `code` / `raw`；长 Notebook 流畅编辑 | Markdown 渲染/编辑双态（双击/`Enter` 编辑，`Shift+Enter`/`Esc` 退出渲染）；**非活跃 Code Cell 使用静态 Lezer 高亮 DOM，仅当前聚焦 Cell 按需挂载唯一 CodeMirror 6 实例**；Raw Cell 等宽源码 + `raw_mimetype` 徽章；长列表 `content-visibility: auto` |
| **Markdown & 数学** | GFM、表格、任务列表、KaTeX、内联 HTML、`attachment:` 图片 | 复用 `renderDiagramMarkdown` + KaTeX + Mermaid + `tableEnhance`，补齐 `cell.attachments` (`attachment:<name>`) base64 映射与 Vault 相对图片加载 |
| **流输出 (`stream`)** | 相邻同流合并、ANSI SGR 彩色、`\r` 覆写进度条与 `\b` 退格、超长折叠（50 行）、Word Wrap 开关 | 抽离 `StatusLine.tsx` 的 `parseAnsi` 至公共 `app/src/ansi.ts`，补齐 `\r`/`\b` 行缓冲模拟；**严格只合并相邻且同 `name`（`stdout`/`stderr`）的 stream，绝不跨越 `display_data`/`execute_result`/`error`** |
| **错误输出 (`error`)** | `ename`/`evalue`/`traceback` 彩色堆栈、折叠、复制 | 走 `ansi.ts` 渲染 + 错误样式条 + 一键复制完整堆栈 |
| **MIME 优先级 & 切换** | 按 `displayOrder` 择优显示 + 单输出 **Change Presentation** | 内置与 VS Code 一致的默认 MIME 优先级表；多 MIME 输出右上角提供 **`···` 切换格式**菜单 |
| **一级基础 MIME（主 DOM）** | `text/markdown`、`text/latex`、`text/plain`、`application/json`、`image/png\|jpeg\|gif\|webp\|svg+xml`、无脚本 `text/html`（Pandas DataFrame） | • `text/latex`：识别 `$...$`、`$$...$$` 及裸 `\begin{equation}`/`\begin{align}` 交 KaTeX；<br>• `image/*`：支持 `metadata.{width,height,unconfined}` + Lightbox 放大/批注/另存；<br>• `image/svg+xml`：DOMPurify 清洗转 `Blob -> <img>`（含脚本降级进沙箱）；<br>• `application/json`：交互可折叠 JSON 树；<br>• 无脚本 `text/html`：DOMPurify 白名单清洗 + Pandas 表格亮/暗主题与横向滚动 |
| **二级富交互 MIME（隔离沙箱）** | 含脚本 `text/html`、Plotly (`vnd.plotly.v1+json/html`)、Vega/Vega-Lite (`v1–v5`)、GeoJSON、VDOM、`ipywidgets` | • **静态优先**：含 `image/png` fallback 时默认秒开静态图 + 右上角「交互模式」开关；<br>• **独立常驻只读沙箱壳页 + `postMessage` 注入 spec/data**：在统一预览入口 `serve_preview_range`（同时覆盖 Tauri `ahfs://`、Android `ipc_bridge` 和 `yi-web` `/fsv/`）为 Plotly 与 Vega 分别提供**独立、不参与 `preview.inline` 64 槽 LRU 淘汰**的只读静态壳页路由（两套壳页拆分避免体积合并，且无需前端把大 JS 上传给服务端）；桌面端内置离线壳页，Android 移动包默认不打入大图表引擎以控 APK 体积（退回静态图或显式点击允许 HTTPS CDN）；<br>• **含脚本 `text/html`**（PyEcharts/Folium/Bokeh 等）：复用 `preview.inline` + `sandbox="allow-scripts"` + 外网显式授权 + 16 实例 LRU 休眠；<br>• **安全自动高度**：严格校验 `event.source === iframe.contentWindow && channelId`，高度 clamp 在 `[120, 1600]px`；<br>• **GeoJSON / VDOM**：主 DOM 轻量安全渲染（GeoJSON 零外网 SVG 投影 + JSON 切换）；<br>• **`ipywidgets`**：无活内核时优雅展示静态快照/fallback 并标注提示 |
| **编辑与工作台交互** | 工具栏（`+ Code`/`+ Markdown`/折叠展开/Clear All Outputs/Raw JSON/导出）、Cell 增删移拖拽、切换类型、Outline、Find | 全覆盖；`NoteFindBar` 支持区分“源码 / 输出”范围查找；`NoteFloatingToc` 同步 Markdown 标题大纲；内核执行留给终端/AI 会话（支持“引用 Cell 到对话”） |

### 3.2 大 Output 剥离（`__yiOutputRef`）、并发一致性与双端通道

解决 `fsapi::MAX_READ = 1 MiB` 与 Relay 4 MiB 单包上限，兼顾编辑零 Base64 重传：

1. **服务端自动剥离与按需懒加载**：
   - 阈值：`INLINE_OUTPUT_THRESHOLD = 128 KiB`，单文件上限 `MAX_NOTEBOOK_BYTES = 20 MiB`，单 Output 上限 `10 MiB`。
   - 超阈值 output 字段替换为紧凑占位：
     ```json
     { "__yiOutputRef": { "id": "c3-o0-image_png", "mime": "image/png", "bytes": 1482910, "sha256": "..." } }
     ```
   - Notes 侧新增 `notes.notebookOutput({ vaultId, path, refId, expectedEtag?, sha256? })`；仓库 FilePanel 侧按 `AGENTS.md` 规范在 `crates/proto` `methods` → `crates/yi-agentd/src/{fsapi.rs, server.rs}` → `crates/client/src/api.rs` 新增 `fs.readNotebook`、`fs.readNotebookOutput`、`fs.writeNotebook`（保持通用 `fsapi::MAX_READ = 1 MiB` 不变；连旧版 Daemon 返回 `METHOD_NOT_FOUND` 时自动降级回 `fs.read` 并提示升级）。
2. **三项一致性硬规则**：
   - **按原磁盘文件 `(refId, sha256) -> rawValue` 查表回填**：绝不按保存时的 Cell 新下标回填，支持拖拽重排、顶部插 Cell、以及复制同一 Cell 后的多次无损回填；
   - **懒拉取 `expectedEtag` / `sha256` 校验**：防止后台 AI 改写 `.ipynb` 后前端按旧 `refId` 拉回错位图片，不匹配即返回 `CONFLICT` 触发前端自动 reload；
   - **Raw JSON 视图瘦身保护**：若当前文档存在未加载的 `__yiOutputRef` 占位符，Raw JSON 模式默认展示“瘦身预览（只读）”并禁止把内部占位对象直接复制/编辑写回，提供「加载完整原文（≤ 安全阈值）」开关后再开放完整源码编辑与复制。
3. **瘦身索引 & 历史防膨胀**：
   - `VaultIndex::scan`（`crates/notes/src/notebook.rs`）仅提取 Markdown 源码 + Code 源码 + 截断纯文本输出（单文件索引文本封顶 `64 KiB`），绝不将完整 `.ipynb` 原文或 Base64 缓存在内存。
   - `notes.db` 的 `history` 表保持纯 UTF-8 `TEXT` 列；`.ipynb` 入库历史快照前剥离 `> 32 KiB` 大 Output（仅保留源码与小文本输出，单篇最多保留 20 条），杜绝数据库膨胀。

---

## 4. 模块二：平台笔记替代 Agent 内置 Artifact

### 4.1 统一归档规范（对齐 Claude Code / Antigravity / Cursor / Kiro / Codex）

- **默认路径**：`<artifactVaultId || activeVaultId>/AI Artifacts/<project-slug>/<标题>.md`（或 `.ipynb`）；无 Git 项目时归入 `AI Artifacts/General/`。不污染项目 Git 仓库，按 `git-common-dir` 归一化仓库名（worktree 同归一项），文件名人类可读。
- **元数据分离**：`.md` 写简洁 Frontmatter（`title`、`project`、`artifact_type`、`tags: [ai-artifact, <type>]`）；`.ipynb` 写 `metadata.yi_console`；机器会话关联（`hostId`、`sessionId`、`role = "artifact"`）与迭代快照全部入 `notes.db` 侧车表。
- **可配置项（`NotesSettings`）**：
  - `artifactEnabled: boolean`（默认 `true`）
  - `artifactVaultId?: string`（默认跟随 `activeVaultId`）
  - `artifactFolder: string`（默认 `"AI Artifacts"`）
  - `artifactGroupBy: "project" | "date" | "flat"`（默认 `"project"`）
  - `artifactWriteMode: "direct" | "followPolicy"`（默认 `"direct"`：独立目录直写 + `undoId` 撤销）
  - `allowArtifactsInPlan: boolean`（默认 `true`）

### 4.2 多 Agent 统一指令注入（零重启、零冲突、全覆盖）

1. **协议扩展**：`crates/proto/src/lib.rs` 的 `ClientMcp` 新增可选字段 `instructions: Option<String>`（`serde(default)` 向后兼容），同步手改 `app/src/types.ts` 的 `SessionClientMcp`。
2. **指纹收敛（保 KV Cache、零旧会话重启）**：
   - 后端 `launch_fingerprint`（`crates/yi-agentd/src/hub/mod.rs`）对 `client_mcp` **仅哈希 `(m.name, m.client_id, tool_names)`**（排除 `instructions`、`offline` 与长 `description`）；
   - 前端 `hasCurrentNotesMcp`（`app/src/notes.ts`）同步只比对 `name`、`clientId` 与工具名列表；`mergeSessionNotesMcp` 对 `info.sideChat` 自动剥离 `instructions`。
3. **会话类型门控**：`hub/mod.rs` 仅当 `is_structured_ai && info.review.is_none() && !info.side_chat && info.bot.is_none() && info.collab.is_none()` 时装配 `StartSpec.client_mcp_instructions`，彻底避免与 Notes Copilot、只读审阅、侧边问答、Bot 与子 Agent 冲突。
4. **全 Agent 投递与 5 处压缩重装统一**：
   - MCP `initialize` 响应同步下发 `instructions`；
   - `adapters/mod.rs` 的 `system_text(spec)` 覆盖 Claude / Codex / Pi；
   - `adapters/acp/mod.rs` 抽取统一 `rearm_post_compaction_notices()` 覆盖全部 **5 处** ACP/Dialect 压缩与回退重装点（`acp/mod.rs`、`antigravity.rs`、`cursor.rs`、`kiro.rs`、`grok/dialect.rs`），并覆盖 `amp/adapter.rs` 首轮提醒。
5. **Agent 无关、兼容原生 `plan` 协议的引导指令**：不点名任何具体工具或私有目录（严守 OCP）；明确面向用户交付的长文报告、计划书、设计稿、分析 Notebook 优先写入 `yi_notes` 并原地迭代，回复中直接输出 `markdownLink` 与导读；保留 Agent 自身退出 `plan` 模式的原生协议交互；桌面端离线时优雅降级为普通 Markdown 回复。

### 4.3 `yi_notes` MCP 增强、`plan` 模式权限与 `confirm` 闭环

1. **只读上下文透传**：`clientmcp.rs` 透传 `cwd`、`projectName`（在 `spawn_blocking` 中用 `GIT_OPTIONAL_LOCKS=0` 解析 `git-common-dir` 并按 `cwd` 缓存，零 async 阻塞）、`sessionTitle`。
2. **新增动作与顶部紧凑摘要**：
   - `create_artifact`、`create_notebook`、`update_notebook`、`get_cell_image`；
   - 所有读写响应顶部 `< 300B` 输出紧凑 `artifact` 摘要对象（`vaultId`, `path`, `title`, `docKind`, `artifactType`, `noteUrl`, `markdownLink`），防模型幻觉及跨 Agent 截断。
3. **写权限优先级硬规则**：
   - **`writePolicy == "readonly"` 与 `readOnlyReview == true` 永远高于 `artifactWriteMode == "direct"`**；
   - 权限档位：`Full` / `ArtifactsOnly`（`plan` 模式且 `allowArtifactsInPlan` 且非只读）/ `ReadOnly`；
   - `ArtifactsOnly` 仅允许在 `artifactVaultId` + `artifactFolder` 内新建制品，以及修改满足“位于 `artifactFolder` 且（`note_sessions` 存在本会话 `role='artifact'` 记录 OR `pending_writes` 存在本会话 staged `create`）”的目标；禁止 `delete`；`detect_secret` 强制生效。
4. **`confirm` 模式完整闭环**：
   - `PendingWrite` 与 `pending_writes` 表补齐 `link_role`、`doc_kind`；
   - `handle_ai_create` 预分配路径时**同时避让磁盘文件与 `pending_writes` 队列中已占用的 `rel_path`**；
   - `load_base_for_ai_edit` 兼容未落盘的 staged `create`，支持多轮 `patch_text` 叠加；
   - 审批 `"create"` 落盘若期间磁盘出现同名文件，报 `notes.conflict` 让用户确认覆盖或另存，**绝不静默改名破坏已有 `yi-note://` 链接**；落盘后自动补写 `note_sessions(role = pw.link_role)`；
   - `.ipynb` 审阅采用 **Cell 级结构化 Diff**（按 cell id/index 对比源码与输出摘要）。

---

## 5. 模块三：聊天链接跳转与右侧优先分屏（`note:` 虚拟 Tab）

1. **协议与解析**：`yi-note://<vaultId>/<encoded-rel-path>[#<encoded-anchor>]`
   - `util.ts` 的 `chatOptions.renderer.link` 优先解析 `yi-note://` 为无 `href` 交互芯片 `a.md-note`（携带 `data-note-vault`、`data-note-path`、`data-note-anchor`，同步加入 `CHAT_URI_SAFE_DATA_ATTR`），同时兼容裸链 `yi-note://...` 与反引号 `` `yi-note://...` ``；
   - `chatFiles.ts` 增加本机已挂载 Vault 目录下 `file://` 路径自动识别兜底。
2. **复用 `FilePanel` 右侧工作台（`note:` 虚拟 Tab）**：
   - `app/src/noteTabPath.ts` 定义 `NOTE_PREFIX = 'note:'`，Tab Key 为 `note:<vaultId>/<encodedRelPath>`（不含 anchor，避免同篇不同章节开重复 Tab）；
   - `app/src/store.ts` 扩展 4 参数 `openFileInPanel(hostId, sessionId, path, opts)` 的 `opts.noteAnchor?: string` 及 `View` 的 `anchor?: string`；
   - `app/src/fileTabPredicates.ts` 新增 `OpenNoteTab` 并在全部磁盘 Tab 谓词中排除 `note:`，杜绝向远端主机误发 `fs.stat` / `fs.read` / `git.diff`；
   - Session 内默认单击优先右侧打开（自动折叠内部文件树），`Ctrl/Cmd + Click` 或非会话上下文跳完整 `NotesView`；右键菜单提供「右侧打开 / 在笔记工作台打开 / 复制链接」；移动端自动继承 `FilePanel` 全屏弹层 + `useBack`。
3. **右侧 `NoteTabPane` 与持久化 Artifact 卡片**：
   - `NoteTabPane` 顶部提供显眼**「在笔记工作台打开」**按钮、模式切换、审批条、引用到聊天、全屏；支持 `notes.version` 实时更新、`notes.changed` 原地同步重命名/回收站、未落盘 `confirm` 草稿预览、离线重试占位；
   - `ChatView.tsx` 使用三级容错解析函数 `extractNoteArtifactMeta(input, output)` 将历史 `notes_call` 写操作升级为永久可点的 Artifact 卡片；`SessionView` 临时通知条与 `SessionNotesTab` 同步升级为优先右侧打开 + 富渲染预览。

---

## 6. 分阶段里程碑（M1–M5）

- **M1（核心主干）**：AI Artifact 平台化 + `ClientMcp.instructions`（指纹剥离/会话门控/5 处 ACP 压缩重装）+ `plan` `ArtifactsOnly` + `confirm` 闭环 + `yi-note://` + `FilePanel` `note:` 右侧优先打开 + `ChatView` 持久化卡片 + 设置 UI。
- **M2（Notebook 只读高保真）**：`crates/notes/src/notebook.rs` + 仓库 `fs.readNotebook`/`Output` + `app/src/ansi.ts` + `NotebookView` 全基础 MIME 渲染（Markdown/KaTeX/Mermaid/`attachment:`/Lezer/ANSI+`\r`/Error/Image/SVG/Pandas HTML/JSON 树/GeoJSON/VDOM/MIME 切换）接入三端。
- **M3（Notebook 完整编辑）**：单 CM6 活跃实例懒挂载、Markdown 双态、完整工具栏与拖拽重排、`outputRef` 原盘无损回填保存、Raw JSON 瘦身保护、Cell 级结构化 Diff、大纲与分域查找。
- **M4（交互沙箱可视化）**：`serve_preview_range` 独立常驻只读 Plotly/Vega 壳页路由 + `postMessage` 注入 spec/data + 校验自动高度 + 16 实例 LRU 休眠 + 含脚本 HTML 沙箱 + 桌面/移动端包体积分离。
- **M5（验证与文档）**：全量 Rust/Node 单测、`npm run build`（含 `i18n:check` & `styles-layers`）、Windows Playwright E2E 回归（截图存 `%USERPROFILE%\Downloads`）与 `docs/internals/` 文档更新。
