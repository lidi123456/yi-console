# Computer use

[简体中文](computer-use.md)

Let a Claude Code, Codex, Cursor, Kiro, Qoder, CodeBuddy or Antigravity chat session operate the signed-in Windows or macOS desktop on its host (open apps, switch windows, read, click and type), with activity and checkpoint screenshots in the conversation.

## Support

Supported: a **signed-in, unlocked desktop** on Windows x64 or macOS 13+ (Intel and Apple silicon). The entry is hidden for Linux, Windows ARM, and terminal sessions. Phones and other computers can connect as clients.

The target is the session host, not the device displaying the client. Services without an interactive desktop, SSH Session 0, locked desktops and secure system desktops report unavailable. Elevated windows, custom controls and application-specific automation depend on Windows and the driver.

The Windows daemon embeds a pinned MIT `cua-driver`. There is no runtime driver download or installation. First use extracts the verified executable and license into `bin/computer-use-<version>/` below the Yi Console data directory. Bundling does not change operating-system or application permissions.

The macOS installer carries cua-driver's own signed `CuaDriver.app`, extracted into the same directory on first use. Computer use on a Mac therefore needs the Yi Console desktop app installed on that Mac; a daemon deployed to a Mac over SSH has no driver and reports "no desktop driver".

### macOS permissions

macOS requires Accessibility and Screen Recording for a program that operates the desktop. They are granted to **Cua Driver** (the driver's own signing identity), not to Yi Console: Yi Console's installer is not signed, so macOS would treat each upgrade as a new program and drop the grants, while Cua Driver has a fixed developer signature and keeps them.

The first time you enable computer use, Cua Driver shows its own permission guide; the Computer use dialog also lists both permissions, and "Open System Settings" goes straight to the right pane, where you switch on "Cua Driver". The status updates by itself. If Screen Recording still shows as not allowed after you granted it, turn computer use off and on again.

## Use

1. Start Yi Console normally on the target computer and open a Claude Code, Codex, Cursor, Kiro, Qoder, CodeBuddy or Antigravity chat session.
2. Click the computer icon (Computer use) right of @ in the composer toolbar.
3. With no reply in progress, enable computer use. The AI can then operate every app on this computer; it finds windows or launches apps itself, with no window to pick first. The tool connects to a session-scoped MCP entry and continues the existing tool session ID where possible.
4. Give a specific task, such as: “Open Notepad and type a line, don't save.” or “Send someone a message in Feishu.”
5. Review activity and screenshots in chat. Click an image to enlarge or save it.

Several sessions can have computer use on at once. Their desktop requests run one at a time, but their actions can still interfere, for example one session switching the foreground window while another is typing, so avoid having two AIs drive the desktop at the same time. Access covers the whole desktop: enable it only for tasks you trust, and stop the AI's reply whenever you need to take over. The AI is told to make sure you asked for hard-to-undo actions such as sending messages, deleting or paying.

With Bots, you can ask a Bot in its session to allow computer use for its tasks (`task.computerUse`; enabling it waits for your confirmation in the session bar). The Bot's own session stays a router and only passes `computer_use: true` to tasks that actually need GUI apps, running at most one desktop task per host at a time. When the target host's desktop is locked or a task stops at a login, QR code or CAPTCHA, the task waits in "Needs you" until you handle it and click "Continue" in the task bar.

Kiro CLI currently cannot pass MCP images directly to its model. Yi Console supplies the captured image as a session artifact for Kiro’s built-in image reader. If file approval is requested, review and allow only that session screenshot.

## Fast batch execution & background control

Once Computer Use is turned on in a chat session, Yi Console automatically accelerates desktop control without any separate window or mode switch:

- **Driver warmup & per-turn context**: Enabling Computer Use immediately pre-warms the native desktop driver in the background, and each turn automatically attaches a compact open-window digest so the model skips redundant `desktop_guide` and `list_windows` roundtrips.
- **Multi-step batching (`desktop_act` / `desktop_observe`)**: The model reads compact `#e1, #e2, ...` element aliases with `desktop_observe`, executes multiple steps in one `desktop_act` call, and automatically receives the post-action UIA diff plus a compact `<=640px` JPEG screenshot whenever visual inspection is needed.
- **Background-first delivery**: Element actions default to background Windows UIA / macOS AX delivery without stealing OS focus so you can keep working in other apps. When an action requires temporary foreground focus (for example, a custom canvas or global shortcut), Yi Console asks once via an in-chat confirmation card, briefly fronts the target window, and restores your previous window afterward.
- **High-risk confirmations & double-Esc emergency stop**: Destructive clicks, credential fields, dangerous hotkeys, and explicit `ask` barriers pause on a native in-chat confirmation card. Pressing **Escape twice** during a batch (or moving/clicking/typing physically during a temporary foreground step) immediately stops execution and pauses the session's desktop grant.

## Stopping and turning off

The UI exposes only an on/off switch, with no separate pause or capture buttons.

- Stopping the AI's reply pauses desktop activity: that session's queued requests are interrupted; other sessions are not affected. Your next message resumes it, and the AI has to read the screen again.
- Clicking the computer icon and choosing Turn off computer use revokes the session's desktop authorization: a desktop request in progress is cancelled and later desktop calls are refused. The AI's reply is not interrupted; stop it yourself if you want. With your next message the tool restarts in the same session without the computer use tools. Ending a session, changing mode and `/clear` also revoke authorization.
- Actions already performed are not rolled back. Interrupted or timed-out actions may need a new screenshot or human verification and are not replayed automatically.
- Closing a client does not automatically end a background task. The daemon can continue while the desktop remains available. Re-enable computer use after a daemon restart.

## Results

“Request returned” means the driver answered; it does not prove that the business task succeeded. The AI should inspect fresh state or a screenshot. Refusal, suspected no-op, timeout and interruption are reported separately.

Screenshots are session artifacts; events contain image references. Capture is on demand or at checkpoints, not a live video stream. Each session retains at most its latest 24 desktop screenshots, up to 80 MiB. Older activity remains, but its image may have been removed. This cache cleanup does not remove user-uploaded images. Existing session artifact cleanup applies when a session is deleted or cleared.

This feature controls operations through the Yi Console desktop gateway. It is not an operating-system sandbox for other processes running as the same user. Start with a test window to check application compatibility.

## Tool coverage

Built on cua-driver 0.34.0, Yi Console exposes the 25 tools that work on the desktop and apps.

| Workflow | Yi Console |
| --- | --- |
| Find windows, launch and switch apps, move windows | `list_apps`, `list_windows`, `launch_app`, `bring_to_front`, `set_window_frame` |
| Screenshot, accessibility tree, verification | `get_window_state`, `get_desktop_state`, `verify_state`, `zoom`, `get_accessibility_tree`, `get_screen_size`, `get_cursor_position` |
| Text, value, shortcuts, menus | `type_text`, `set_value`, `press_key`, `hotkey`, `invoke_menu` |
| Click, double/right click, drag, scroll | `click`, `double_click`, `right_click`, `drag`, `scroll`, `move_cursor` |
| Clipboard | `clipboard_read`, `clipboard_write` |
| Browser CDP tools (`browser_*`, `page`) | Not exposed; web tasks use the AI tool's own browser support |
| Kill process, recording/replay, driver sessions, config, install/update | Not exposed; managed by the application |

Cross-application workflows, native file dialogs and pop-ups work. Actual accessibility support must be tested per application.

Yi Console turns computer use on per session from the composer toolbar without requiring upfront window selection, and labels each action's target window in its chat tool row. External servers use the [generic MCP configuration](mcp.en.md) and share the same provider integration.
