# petdex-windows

Native Windows desktop shell for Petdex, built in Rust on top of `petdex-core`.

## Architecture

- Uses direct `#[cfg(target_os = "windows")]` `extern "system"` FFI bindings to `user32.dll`, `kernel32.dll`, `gdi32.dll`, and `shell32.dll`.
- Creates a borderless transparent topmost tool window (`WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`, `0x00080088`) via `RegisterClassExW`, `CreateWindowExW`, and `SetLayeredWindowAttributes`.
- Supports left-click dragging via `WM_NCHITTEST` (`HTCAPTION`), right-click context menu (`CreatePopupMenu`, `AppendMenuW`, `TrackPopupMenu`), and a system tray icon (`Shell_NotifyIconW`).
- Runs a Win32 timer (`SetTimer`) that ticks `PetAnimationEngine` and syncs state from the loopback `HookServer` (`AttentionCoordinator`).
- Slices `8x9` sprite atlas frames and computes work-area placement in pure Rust so unit tests run on Windows, macOS, and Linux.

## Usage dashboard and local agent activity

Double-click the pet or choose **用量统计** from its context menu to open the dashboard. Running `petdex-windows.exe --usage` also opens it, including when Petdex is already running.

The dashboard reads `%USERPROFILE%\.cc-switch\cc-switch.db` through Windows SQLite. It uses the usage schema in CC Switch v4.0.47 and shows totals for Codex, Antigravity, DeepSeek Harness, and ZCode, with a per-model breakdown. The dashboard refreshes only while open. CC Switch is responsible for importing usage.

Petdex follows local Codex journals, Antigravity conversation summaries, DeepSeek Harness session journals, and ZCode event logs. File notifications drive these read-only integrations inside the desktop process. Session status updates can animate the pet and appear in its task bubbles. Antigravity's conversation index supplies running and idle states. ZCode tracks turns that start while Petdex is running.

## Build and Run

Run tests on any OS:

```sh
cd crates/petdex-windows
cargo test
```

Build the release binary on Windows:

```sh
cd crates/petdex-windows
cargo build --release
```

Run the Windows host (optional environment overrides):

```sh
PETDEX_HOOK_PORT=7777 PETDEX_UPDATE_TOKEN=petdex-dev-token cargo run --release
```
