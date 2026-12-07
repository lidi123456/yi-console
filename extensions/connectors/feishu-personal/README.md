# Feishu Personal Bridge Connector (`feishu-personal`)

Zero-dependency YCP v1.0 connector for bridging a **Personal Feishu account** (without requiring an enterprise Feishu bot app) into Yi Console Bots.

## How It Works
1. Starts a strictly loopback-only HTTP bridge at `http://127.0.0.1:19820` (configurable via `listenPort`, valid range `1024..65535`). Every bridge request must include the `X-Bridge-Secret` header matching the configured `bridgeSecret` (requests carrying a browser `Origin` header are rejected with `403`).
2. Any local personal-Feishu message capture tool (Playwright script or desktop automation forwarder) posts incoming messages to `POST /ingest` with `X-Bridge-Secret`:
   ```bash
   curl -X POST http://127.0.0.1:19820/ingest \
     -H "Content-Type: application/json" \
     -H "X-Bridge-Secret: <your-bridge-secret>" \
     -d '{
       "chatId": "dm:alice",
       "chatType": "dm",
       "senderId": "u_alice",
       "senderName": "Alice",
       "text": "帮我看下昨晚构建为什么挂了"
     }'
   ```
   > **Owner identity**: Client-supplied `isOwner` (and `senderRole: "owner"`) fields in `/ingest` payloads are **not trusted** and are ignored. Owner authorization is verified by Yi Console via `BotConfig.owners` / `claim_owner` (the connector only marks `senderRole: "owner"` locally when `senderId` matches the configured `ownerId`).
3. **Zero-token text confirmation**: When a Bot asks for confirmation, it sends a concise plain-text message carrying `[int_xxxxxxxxxx]`. Reply directly in Feishu with:
   - `approve #int_xxxxxxxxxx` / `确认 #int_xxxxxxxxxx` / `同意 #int_xxxxxxxxxx` → approve once
   - `always #int_xxxxxxxxxx` / `总是允许 #int_xxxxxxxxxx` → approve and auto-learn policy rule
   - `reject #int_xxxxxxxxxx <reason>` / `拒绝 #int_xxxxxxxxxx 原因` → reject with note
   - `option #int_xxxxxxxxxx 1` / `选择 #int_xxxxxxxxxx 1` → pick option #1
4. **Outbound delivery**: Either configure a loopback-only `outboundWebhookUrl` to push outbound messages directly to your local sender script (carrying `X-Bridge-Secret`), or poll `GET /outbox/poll` + `POST /outbox/done` with the `X-Bridge-Secret` header.
