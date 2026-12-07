# Yi Console 外部连接器与 SDK（YCP v1.0）

[English](README.en.md)

本目录维护基于 **Yi Connector Protocol (YCP v1.0)** 的多语言官方 SDK 与开箱即用外部连接器扩展。

## 目录结构

```text
extensions/
├── sdks/
│   ├── python/         # 零依赖 Python 3.10+ 异步 SDK（支持 Managed Stdio 与 Standalone WS）
│   ├── typescript/     # 零依赖 Node 22+ TypeScript SDK（原生 WebSocket + Stdio）
│   └── go/             # 零依赖 Go 1.22+ SDK
└── connectors/
    ├── example-echo/   # 最小参考连接器 & 规则/卡片测试工具
    ├── feishu-bot/     # 飞书 / Lark 开放平台长连接机器人（互动卡片双向确认 + 工具）
    └── feishu-personal/# 个人飞书消息桥接器（本地回环 HTTP 接入 + 文本指令确认）
```

## 快速上手

1. 启动 Yi Console（守护进程 `yi-agentd` 自动开启本地 YCP 网关 `ws://127.0.0.1:19800/ycp/v1`）。
2. 打开 **连接器** 页面：
   - **托管模式（Managed Stdio）**：点击「扫描本地扩展」→ 选择任一扩展「一键接入」→ 绑定到 Bot。
   - **独立模式（Standalone WS）**：点击「新建外部连接器」生成 `ycp_v1_...` Token，再用任意语言连接本地网关。
3. 协议规范与合规测试套件见 [`protocol/ycp-v1/`](../protocol/ycp-v1/SPEC.md)。
