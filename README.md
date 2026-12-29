<p align="center">
  <img src="assets/Icon.png" width="124" alt="">
</p>
<h1 align="center">Codex Switch</h1>
<p align="center">
  Switch models and ChatGPT accounts from the macOS menu bar.<br>
  Track usage and see how much of your limit is left while you work.
</p>
<p align="center">
  <a href="https://github.com/luca-labarbera/CodexSwitch/releases/download/v1.0.11/Codex-Switch-1.0.11-arm64.dmg"><strong>Download DMG</strong></a>
  &nbsp; · &nbsp;
  <a href="https://github.com/luca-labarbera/CodexSwitch/releases/download/v1.0.11/Codex-Switch-1.0.11-arm64.pkg">Get the PKG</a>
  &nbsp; · &nbsp;
  <a href="https://github.com/luca-labarbera/CodexSwitch/releases/latest">Release notes</a>
</p>
<p align="center"><sub>macOS 13+ &nbsp; · &nbsp; Apple silicon &nbsp; · &nbsp; Signed by Luca La Barbera &nbsp; · &nbsp; Apple notarized</sub></p>

![Codex Switch dashboard showing remaining quota, hourly token usage and recent requests with sample data](docs/dashboard.png)

## What you can do

- **Choose your models.** Connect providers and decide which models appear in the Codex picker.
- **Manage accounts.** Select a ChatGPT account or let the router choose from a pool of saved accounts.
- **Check usage.** See token trends, active requests and reported balances. Dynamic Island shows the remaining five-hour limit when available, then the weekly or monthly limit.

The local router and menu bar run in Rust. The dashboard opens in macOS WebKit and closes independently of the router.

## Install

You’ll need the Codex app. Both downloads include the same installer.

1. Open the DMG and run the installer inside it, or use the standalone PKG. Both install the same app.
2. Open Codex Switch from Applications.
3. For a new setup, sign in to Codex and open the model picker once. Choose **Collega Codex…** from the provider icon in the menu bar, then reopen Codex.
4. Choose **Apri Codex Switch…** to open the dashboard. Use **Models** to connect providers and choose visible models. Reopen Codex to reload its picker.

Keep Codex Switch running while you chat. Closing the dashboard leaves the router active. Click the Dock icon to reopen the dashboard or use the menu bar icon for quick controls. Toggle **Dynamic Island** from the menu bar to show or hide the activity dot and remaining percentage.

**Updating an existing installation?** Wait for active chats to finish, quit the previous router, install the update and reopen Codex Switch. Your existing profile stays in `~/.codex/codex-router`. Skip the connection step if Codex is already routed.

## Native GPT streaming

Codex Switch can reuse a WebSocket connection for native GPT responses. Other providers use HTTP streaming. If a WebSocket cannot be opened, Codex can switch to HTTP before sending the prompt. The router never automatically resends a prompt after a WebSocket disconnect.

Up to 12 WebSockets share a 512 MiB input budget. Idle connections reserve no message space. Each message can be up to 96 MiB before pruning. Extra connections use HTTP streaming. If a message exceeds the available budget, that chat switches to HTTP on its next connection attempt. The budget covers incoming WebSocket payloads only.

New connections created by Codex Switch enable WebSocket support. For an existing setup, set `supports_websockets = true` in the active local provider section of `~/.codex/config.toml` and reopen Codex. Set it back to `false` to prefer HTTP.

## Privacy and costs

The router listens on `127.0.0.1:4202`. Requests go to the provider serving your model. Automatic failover can send a request to another enabled provider and incur charges. Disable it in **Settings** to prevent this.

Enable credential access in Settings to use saved keys and account profiles. New API keys are stored in macOS Keychain. Sharing the main Codex session is a separate opt-in. The usage charts show local measurements. Balances and quotas depend on what each provider reports.

## Build from source

Install Xcode 26 or later (including the asset catalog compiler), stable Rust and Node.js 22.12+ with npm. From the repository root run

```sh
npm --prefix ui ci
npm --prefix ui run check
cargo test --locked --release
./scripts/build-macos.sh
```

The development build is in `target/Codex Switch.app`. Run `npm --prefix ui test` with Chrome or Chromium installed to test the dashboard. For an isolated router profile, set `CODEX_SWITCH_STATE` to an empty directory and run `target/release/codex-switch init`.

## Disconnect

For a connection created by Codex Switch, turn off **Codex connection** in Settings and reopen Codex before quitting the router. Custom configurations must be restored by their owner.

[MIT license](LICENSE) · [Credits](NOTICE.md)
