#![cfg_attr(windows, windows_subsystem = "windows")]

mod runtime;
mod services;
mod state;
mod theme;
mod update;
mod views;

use iced::{Size, Theme};

use services::window_state::DesktopState;
use state::App;
use theme::{iced_theme, ui_font};

fn app_title(app: &App) -> String {
    let title = app.snapshot.title.trim();
    if title.is_empty() || title == "新对话" {
        "LMCODE".to_string()
    } else {
        format!("{title} — LMCODE")
    }
}

fn app_theme(app: &App) -> Theme {
    iced_theme(app.theme_mode)
}

fn load_window_icon() -> Option<iced::window::Icon> {
    const ICON_BYTES: &[u8] = include_bytes!("../icons/icon.png");
    let decoded = image::load_from_memory(ICON_BYTES).ok()?.into_rgba8();
    let (w, h) = decoded.dimensions();
    iced::window::icon::from_rgba(decoded.into_raw(), w, h).ok()
}

fn init_desktop_lmcode_home() {
    if std::env::var_os("LMCODE_HOME")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return;
    }
    if let Some(cfg_dir) = dirs::config_dir() {
        let electron_home = cfg_dir.join("@liumir").join("lmcode-desktop");
        if electron_home.join("config.toml").is_file() {
            // Safe: invoked on the main thread before any worker threads or
            // Tokio runtime are spawned.
            unsafe {
                std::env::set_var("LMCODE_HOME", &electron_home);
            }
        }
    }
}

fn main() -> iced::Result {
    // Share Electron LMcode Desktop's userData directory (config.toml, 500+
    // sessions, mcp.json, memory, AGENTS.md) automatically when present.
    init_desktop_lmcode_home();

    // Enforce single desktop instance on Windows unless explicitly bypassed for smoke testing.
    #[cfg(windows)]
    let _single_instance = if std::env::var_os("LMCODE_ALLOW_MULTI_INSTANCE").is_some() {
        None
    } else {
        match services::system::SingleInstanceGuard::acquire() {
            Some(guard) => Some(guard),
            None => return Ok(()),
        }
    };

    let persisted = DesktopState::load();
    let window_settings = iced::window::Settings {
        size: Size::new(persisted.window_width, persisted.window_height),
        min_size: Some(Size::new(920.0, 620.0)),
        icon: load_window_icon(),
        exit_on_close_request: false,
        ..Default::default()
    };

    iced::application(update::boot, update::update, views::view)
        .title(app_title)
        .subscription(update::subscription)
        .theme(app_theme)
        .default_font(ui_font())
        .window(window_settings)
        .run()
}
