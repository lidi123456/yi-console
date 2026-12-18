<p align="center"><img src="app/public/icon.svg" width="96" alt="Yi Console"></p>

<h1 align="center">Yi Console</h1>

<p align="center">在一个窗口里使用和管理所有 AI 编程工具：本机的、服务器上的，在电脑和手机上都能用。</p>

<p align="center">简体中文 · <a href="README.en.md">English</a></p>

---

Claude Code、Codex 这类 AI 编程工具都跑在命令行里：开多个会话要开多个终端；换台电脑、关了终端，进行到一半的任务就看不到了；想在手机上看一眼进度更是麻烦。

Yi Console 把它们统一管起来：

### 多工具与会话
- **一个界面用多种工具**：Claude Code、Codex、Cursor、Kiro、Qoder、CodeBuddy、Antigravity、OpenCode、Pi、GitHub Copilot、Kimi Code、TRAE、Goose、Amp、Devin、Grok，以及普通终端、独立文件工作区和独立 Web 浏览器会话。
- **会话不会断**：每台机器上有一个后台服务托管所有会话。关掉窗口、电脑休眠、手机切到后台，工具都继续干活；回来后接着看。Android 端还配备双进程后台保活与原生通知。
- **对话与终端无缝协作**：在对话界面（消息、工具调用、文件改动、审批按钮）和工具自己的终端界面之间随时切换且不丢上下文；支持运行中直接插话引导（Claude Code、Codex、Antigravity、Qoder、CodeBuddy、Kiro、Pi、Grok）、持久化消息队列、统一 `/<skill>` 技能调用、Mermaid 图表与 KaTeX 数学公式、提问大纲与历史导航。
- **接上以前的会话**：按项目分组批量导入外部 CLI 历史会话（不启动进程）、在对话中 `@` 引用其他会话，或通过 `yi_console` 把一个会话交给另一个工具接着做。

### 工作区、Git Worktree 与 AI 代码审阅
- **顺手的代码工作区**：文件树与 CodeMirror 编辑器、`Ctrl/Cmd+Click` 跳转定义与查看引用（内置 20+ 语言并支持 Universal Ctags 回退）、独立 Diff 标签页与总览标尺、正则搜索替换、端口转发、底部终端面板。
- **Git Worktree 隔离与每轮检查点**：Git 仓库新建会话默认开启隔离 worktree，自动语义命名会话和分支、支持随时重命名分支与分支/worktree 管理；每轮对话自动记录隐藏 git 检查点，可按「未提交 / 分支 / 单轮」查看改动。
- **跨工具只读 AI 审阅与旁路会话**：在工作区右侧面板并行打开只读 AI 代码审阅或旁路辅助会话（Side Chat），直接在 Diff 行间查看审阅卡片、按严重度筛选，并一键采纳到主会话处理。

### 浏览器、操作电脑与 AI 扩展
- **独立 Web 浏览器与 AI 浏览器**：支持多标签浏览、持久化 Cookie/缓存容器、全局书签、下载管理、F12 开发者工具及内置 Ask AI 副驾（Windows 原生 WebView2 内嵌，可一键切到宿主 Chrome CDP）；也可在会话中开启 AI 浏览器，让 AI 在独立 Chrome / Edge 里操作网页、看请求和控制台，画面实时显示在面板里，随时可以接手或叫停。
- **操作电脑**：让 AI 操作主机上已登录的 Windows 或 macOS 桌面，打开应用、点击、输入，截图带回聊天。
- **跨工具长期记忆与外接 MCP**：主机级和项目级个人 Markdown 记忆（存于仓库外），按需渐进式提供给全部 7 款 AI 工具，支持确认/撤销以及从 `.cursor/rules`、`CLAUDE.md`、`AGENTS.md`、`GEMINI.md` 等导入；外接 MCP 服务器在主机设置里统一配置并按工具分配。
- **Bot 与连接器**（桌面版）：常驻的 AI 会话，接入 GitHub、飞书等沙箱 WASM 连接器，支持 SOP、定时巡检、草稿审批、分层记忆与自动派发任务会话，需要人时才提醒你。手机上可以远程查看和管理。

### 总览、多账号与远程机器
- **总览看板、多账号与用量洞察**：四列状态总览（需要你处理、运行中、待查看、空闲 / 已结束）、新建会话用量卡片（token、费用、365 天活跃热力图与多主机/日期筛选）、多账号并行额度面板；每个工具可保存多个登录账号和 API Key，会话内随时切换，额度用完按顺序自动切备用账号，恢复后自动续跑。
- **管远程机器**：通过 SSH 连服务器，首次连接自动部署后台服务，不用手动安装也不开端口；家里或公司内网的电脑，可经中继服务器从手机或另一台电脑扫码配对连接，全程端到端加密。

支持 Windows、macOS、Linux 桌面，以及 Android 手机（含双进程后台保活与原生内置浏览器；iOS 可以自行构建开发包）。桌面版和 Android 版都能在 App 内自动更新。界面有中文和英文。

## 安装

1. 到 [Releases](../../releases) 下载对应系统的安装包：

   | 系统 | 文件 |
   |---|---|
   | Windows | `*-setup.exe` 或 `.msi` |
   | macOS | `.dmg` |
   | Linux | `.deb`、`.rpm` 或 `.AppImage` |
   | Android | `.apk` |

   安装包目前没有做代码签名：Windows 可能弹出 SmartScreen 提示，点「更多信息 → 仍要运行」；macOS 第一次打开时在访达里右键 App 选「打开」。

2. 在要使用的机器上装好 AI 编程工具并登录，至少装一个：

   | 工具 | 准备 |
   |---|---|
   | Claude Code | 安装 `claude` 并登录 |
   | Codex CLI | 安装 `codex` 并登录 |
   | Cursor CLI | 安装 `cursor-agent`，执行 `cursor-agent login` |
   | Kiro CLI | 安装 `kiro-cli` 并登录 |
   | Qoder CLI | 安装 `qodercli`，执行 `qodercli login` |
   | CodeBuddy Code | `npm i -g @tencent-ai/codebuddy-code`，运行 `codebuddy` 后输入 `/login` |
   | Antigravity CLI | 安装 `agy`，运行一次 `agy` 登录（远程主机上用 `agy acp --login`） |
   | OpenCode | 安装 `opencode`，运行 `opencode auth login` 或在交互界面 `/connect` 配置模型供应商（也内置免费模型） |
   | Pi | 安装 `pi`（`@earendil-works/pi-coding-agent`），运行 `pi auth login <provider>` 或配置对应供应商 API Key |
   | Devin CLI | 安装 `devin`，执行 `devin auth login` 或配置 `WINDSURF_API_KEY` |
   | Grok Build | 安装 `grok`（`@xai-official/grok`），执行 `grok login --device-auth` 或配置 `XAI_API_KEY` |

   不装 AI 工具也可以，只把它当终端、文件工作区或浏览器用。

## 快速上手

1. 打开 Yi Console，直接进入新建会话页面。左侧「本机」会自动启动并连上后台服务，不用另外安装。
2. 选择主机、工作目录（Git 仓库默认新建隔离 worktree，并行开多个会话互不干扰）、工具和「对话」或「终端」界面。
3. 在输入框里说出你的需求。AI 要改文件或执行命令时，会弹出审批卡片；也可以在输入框左下角切换权限模式（如「自动接受编辑」或「全部放行」），并在 AI 运行过程中直接插话引导或排队后续指令。
4. 点击右上角按钮打开右侧工作区：浏览和编辑文件、`Ctrl/Cmd+Click` 跳转定义、查看未提交/分支/单轮 diff，或发起只读 AI 代码审阅和旁路会话。
5. 关掉桌面窗口也没关系，AI 会话由后台服务托管继续运行，再打开 App 即可接着看；App 运行期间（以及 Android 后台服务）会在完成或需要审批时发送系统通知。

更多用法见[使用手册](docs/guide.md)。

## 连接其他机器

- **SSH 服务器**：点左侧栏「添加 / 管理主机」（或左下角设置图标进入统一设置 → 连接与远程）添加主机，也可以从 `~/.ssh/config` 导入。第一次连接时，Yi Console 会自动把后台服务上传到服务器并启动，不需要在服务器上手动安装任何东西，也不会在服务器上开放端口。
- **手机或另一台电脑连这台电脑**：电脑在内网、从外面连不进来时，用中继服务器转发。先在一台有公网地址的服务器上部署中继（一个独立的小程序），然后在电脑的「连接与远程」里生成二维码，手机扫码配对即可。数据端到端加密，中继服务器看不到内容。

详细步骤见[远程连接与中继](docs/remote.md)。

## 工作原理

```
  桌面 / 手机 App                         浏览器（yi-web，开发调试用）
        │
        ├── 本机 ──────────────── yi-agentd ── Claude Code / Codex / Cursor / Kiro / Qoder / CodeBuddy / Antigravity / OpenCode / Pi / Devin / Grok / … / 终端 / 文件 / 浏览器
        ├── SSH ───────────────── yi-agentd ── …
        └── 中继（端到端加密）── yi-agentd ── …
```

每台机器上运行一个后台服务 `yi-agentd`，负责启动和托管 AI 工具进程、保存会话记录。它只通过本机的 socket / 命名管道通信，不监听任何网络端口；远程访问都经 SSH 或中继转发。App 只是界面，断线后重新连上，会从断点继续接收消息。

## 文档

- [使用手册](docs/guide.md)：会话、对话输入框、终端、文件和改动、快捷键、通知、数据位置
- [远程连接与中继](docs/remote.md)：SSH 主机、经中继连接、部署中继服务器、网络代理
- [操作电脑](docs/computer-use.md)：支持范围、权限、使用步骤
- [外接 MCP 服务器](docs/mcp.md)
- [编写 Bot 连接器](docs/connectors.md)
- [开发指南](docs/development.md)：从源码构建、项目结构、打包发布
- [中继安全设计](docs/relay-security.md)
- [接入新的 AI 工具](docs/adding-a-tool.md)

## 参与开发

欢迎提交 Issue 和 Pull Request。从源码构建见[开发指南](docs/development.md)，统一构建入口为 `python3 scripts/build.py --list`，支持本地组件和 CI 各平台安装包；改代码前请先读 [AGENTS.md](AGENTS.md)（英文，主要给 AI 编程助手看，也是项目结构和约定的说明）。

## 开源协议

[MIT License](LICENSE)

Claude Code、Codex、Cursor、Kiro、Qoder、CodeBuddy、Antigravity、OpenCode、Pi、Devin、Grok 是各自所有者的商标，Yi Console 与这些公司没有关联。界面中的工具图标取自 [@lobehub/icons](https://github.com/lobehub/lobe-icons)（MIT）及各开源项目徽标（MIT）。
