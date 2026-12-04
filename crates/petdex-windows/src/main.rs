#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

#[cfg(windows)]
mod activity_watch;
#[cfg(windows)]
mod antigravity_activity;
mod bubble_window;
mod catalog_client;
#[cfg(windows)]
mod codex_activity;
#[cfg(windows)]
mod dsh_activity;
mod physics;
mod popup_menu;
mod settings_window;
mod sprite_loader;
#[cfg(windows)]
mod usage_panel;
#[cfg(windows)]
mod usage_store;
mod win32_host;
#[cfg(windows)]
mod windows_sqlite;
#[cfg(windows)]
mod zcode_activity;

use petdex_core::DEFAULT_HOOK_PORT;
use win32_host::{Win32HostConfig, Win32PetHost};

fn main() -> std::io::Result<()> {
    let show_usage = std::env::args_os().skip(1).any(|arg| arg == "--usage");
    #[cfg(windows)]
    if win32_host::request_existing_window(show_usage) {
        return Ok(());
    }
    let token = std::env::var("PETDEX_UPDATE_TOKEN")
        .unwrap_or_else(|_| "petdex-dev-token".to_string());
    let port = std::env::var("PETDEX_HOOK_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(DEFAULT_HOOK_PORT);

    if let Err(err) = petdex_core::runtime_token::write_runtime_token(&token) {
        eprintln!("petdex-windows: failed to write runtime update token: {err}");
    }

    let config = Win32HostConfig {
        hook_port: port,
        ..Win32HostConfig::default()
    };

    let mut host = Win32PetHost::start(config, token)?;
    host.run(show_usage);
    Ok(())
}
