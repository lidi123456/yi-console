# Yi Console External Connectors & SDKs (YCP v1.0)

[中文](README.md)

This directory contains first-party multi-language SDKs and ready-to-use external connectors implementing the **Yi Connector Protocol (YCP v1.0)**.

## Layout

```text
extensions/
├── sdks/
│   ├── python/         # Zero-dependency Python 3.10+ async SDK (Managed Stdio & Standalone WS)
│   ├── typescript/     # Zero-dependency Node 22+ TypeScript SDK (native WebSocket & Stdio)
│   └── go/             # Zero-dependency Go 1.22+ SDK
└── connectors/
    ├── email/          # Universal Email (isolated IMAP IDLE/polling + SMTP + resources + MCP)
    ├── example-echo/   # Minimal reference connector & interactive rule/card test tool
    ├── feishu-bot/     # Feishu / Lark Open Platform long-connection bot (interactive cards + tools)
    ├── gitlab/         # GitLab Cloud & Self-Hosted (Todos / MR / Issue / pipelines + MCP)
    ├── jira/           # Jira Cloud (v3 /search/jql + ADF) & Server/DC (v2 + PAT) + MCP
    ├── webhook/        # Universal Webhook Gateway (inbound verification + 7 outbound presets + SSRF protection + MCP)
    └── wechat-ilink/   # Personal WeChat (ClawBot / iLink QR login + long polling + plain-text approvals + MCP)
```

## Quick Start

1. Start Yi Console (`yi-agentd` automatically starts the local YCP gateway on `ws://127.0.0.1:19800/ycp/v1`).
2. Open the **Connectors** page:
   - **Managed Stdio**: Click **Scan local extensions**, pick an extension, configure credentials, and bind it to one or more Bots.
   - **Standalone WebSocket**: Create a standalone connector to generate a `ycp_v1_...` token and connect from any language or process.
3. See [`protocol/ycp-v1/`](../protocol/ycp-v1/SPEC.en.md) for the full specification, OpenRPC contract, JSON Schema, and conformance test suite.
