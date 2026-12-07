# Example Echo Connector

Minimal zero-dependency Python connector implementing **YCP v1.0** via `extensions/sdks/python/yi_connector.py`.

## Managed Mode (Recommended)
1. Open **Connectors** in Yi Console and click **Scan local extensions**.
2. Click **Set up** next to `Example Echo Connector`, bind it to a Bot, and save.
3. Expand **Tools** on the connector card and test `echo_ping` or `echo_simulate_event`.

## Standalone Mode (WebSocket)
1. Create a Standalone external connector in Yi Console and copy the token.
2. Run:
   ```bash
   YCP_TOKEN="ycp_v1_..." python3 extensions/connectors/example-echo/main.py
   ```
