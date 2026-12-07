# Feishu / Lark Open Platform Bot Connector (`feishu-bot`)

Zero-dependency Python connector implementing **YCP v1.0** for Feishu / Lark Open Platform enterprise bots using official persistent WebSocket long-connection (no public IP or webhook URL required).

## Features
- **Inbound**: Receives `im.message.receive_v1` (text, rich text/post, interactive cards, images, files), strips `@mentions` accurately to set `routing.addressed`, resolves user names via Contact API (cached in YCP `kv`), and prevents DM thread bleed.
- **Outbound & Interactive Confirmations**:
  - `reply` / `send` / `notify` in Markdown or plain text.
  - `confirm`: Renders native **Feishu Interactive Cards** with clickable `Approve` / `Always allow` / `Reject` / custom option buttons.
  - `card.action.trigger` callback: Verifies the clicking user's `open_id` against the Bot's authorized `owners` list, resolves the interaction via YCP `interactions/resolve`, and updates the card in-place via `action="update"` (syncing seamlessly whether confirmed in Feishu OR Desktop App!).
- **Bot Tools**: `feishu_list_chats`, `feishu_get_user`, `feishu_read_doc`, `feishu_send_message`.

## Setup in Feishu Open Platform
1. Create an enterprise app at `open.feishu.cn` (or `open.larksuite.com`), enable **Bot** capability, and grant permissions:
   - `im:message`, `im:message:send_as_bot`, `im:message:readonly`, `im:chat:readonly`, `contact:user.base:readonly`, `docx:document:readonly` (optional for doc reading).
2. In **Events & Callbacks**, choose **Long Connection (WebSocket)** and subscribe to:
   - Event: `im.message.receive_v1`
   - Callback: `card.action.trigger`
3. In Yi Console → **Connectors** → **Scan local extensions** → **Set up** `Feishu / Lark Open Platform Bot`, enter `appId`, `appSecret`, and `ownerOpenId`, and bind it to your Bot.
4. Add your Feishu `open_id` (`ou_...`) to your Bot's `owners` list and add this connector to `notify` so confirmations push interactive cards straight to your Feishu DM!
