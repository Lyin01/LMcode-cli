//! OS-level integrations: single-instance guard, system tray, global
//! hotkeys (`Ctrl+Shift+L` / `Ctrl+Shift+M`), file/URL open, Explorer reveal,
//! and VS Code launch.

use std::path::Path;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemAction {
    ShowWindow,
    MinimizeWindow,
    NewSession,
    OpenSettings,
    QuitApp,
}

/// Holds the native system tray icon and global hotkey registrations alive for
/// the lifetime of the desktop process.
pub struct NativeOsHandles {
    _tray: Option<TrayIcon>,
    _hotkey_manager: Option<GlobalHotKeyManager>,
    pub show_hotkey_id: Option<u32>,
    pub minimize_hotkey_id: Option<u32>,
    pub menu_show_id: Option<String>,
    pub menu_new_id: Option<String>,
    pub menu_settings_id: Option<String>,
    pub menu_quit_id: Option<String>,
}

impl NativeOsHandles {
    pub fn init() -> Self {
        let mut handles = Self {
            _tray: None,
            _hotkey_manager: None,
            show_hotkey_id: None,
            minimize_hotkey_id: None,
            menu_show_id: None,
            menu_new_id: None,
            menu_settings_id: None,
            menu_quit_id: None,
        };

        // System tray with native menu
        if let Ok(icon) = load_tray_icon() {
            let menu = Menu::new();
            let show_item = MenuItem::new("显示 LMCODE", true, None);
            let new_item = MenuItem::new("新建对话", true, None);
            let settings_item = MenuItem::new("设置", true, None);
            let quit_item = MenuItem::new("退出", true, None);
            let _ = menu.append(&show_item);
            let _ = menu.append(&new_item);
            let _ = menu.append(&settings_item);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&quit_item);

            handles.menu_show_id = Some(show_item.id().0.clone());
            handles.menu_new_id = Some(new_item.id().0.clone());
            handles.menu_settings_id = Some(settings_item.id().0.clone());
            handles.menu_quit_id = Some(quit_item.id().0.clone());

            if let Ok(tray) = TrayIconBuilder::new()
                .with_tooltip("LMCODE")
                .with_icon(icon)
                .with_menu(Box::new(menu))
                .build()
            {
                handles._tray = Some(tray);
            }
        }

        // Global shortcuts: Ctrl+Shift+L (show/focus), Ctrl+Shift+M (minimize)
        if let Ok(manager) = GlobalHotKeyManager::new() {
            let show_hk = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
            let min_hk = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyM);
            if manager.register(show_hk).is_ok() {
                handles.show_hotkey_id = Some(show_hk.id());
            }
            if manager.register(min_hk).is_ok() {
                handles.minimize_hotkey_id = Some(min_hk.id());
            }
            handles._hotkey_manager = Some(manager);
        }

        handles
    }

    /// Non-blocking poll for tray menu clicks and global hotkey presses.
    pub fn poll_actions(&self) -> Vec<SystemAction> {
        let mut actions = Vec::new();
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            let id = &event.id.0;
            if self.menu_show_id.as_deref() == Some(id.as_str()) {
                actions.push(SystemAction::ShowWindow);
            } else if self.menu_new_id.as_deref() == Some(id.as_str()) {
                actions.push(SystemAction::NewSession);
            } else if self.menu_settings_id.as_deref() == Some(id.as_str()) {
                actions.push(SystemAction::OpenSettings);
            } else if self.menu_quit_id.as_deref() == Some(id.as_str()) {
                actions.push(SystemAction::QuitApp);
            }
        }
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.state == global_hotkey::HotKeyState::Pressed {
                if self.show_hotkey_id == Some(event.id) {
                    actions.push(SystemAction::ShowWindow);
                } else if self.minimize_hotkey_id == Some(event.id) {
                    actions.push(SystemAction::MinimizeWindow);
                }
            }
        }
        actions
    }
}

fn load_tray_icon() -> Result<Icon, String> {
    const ICON_BYTES: &[u8] = include_bytes!("../../icons/icon.png");
    let decoded = image::load_from_memory(ICON_BYTES)
        .map_err(|err| err.to_string())?
        .into_rgba8();
    let (w, h) = decoded.dimensions();
    Icon::from_rgba(decoded.into_raw(), w, h).map_err(|err| err.to_string())
}

pub fn open_external_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("仅允许打开 http:// 或 https:// 链接".to_string());
    }
    open::that(trimmed).map_err(|err| format!("无法打开链接: {err}"))
}

pub fn open_local_path(path: &Path) -> Result<(), String> {
    open::that(path).map_err(|err| format!("无法打开路径 {}: {err}", path.display()))
}

pub fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Normalize forward slashes to Windows backslashes for `explorer.exe`.
        let normalized = path.to_string_lossy().replace('/', "\\");
        if path.is_dir() {
            std::process::Command::new("explorer.exe")
                .arg(&normalized)
                .spawn()
                .map_err(|err| format!("打开资源管理器失败: {err}"))?;
        } else {
            // Use `raw_arg` so `/select,"path with spaces"` isn't wrapped as `"/select,path"`.
            let escaped = normalized.replace('"', "");
            std::process::Command::new("explorer.exe")
                .raw_arg(format!("/select,\"{escaped}\""))
                .spawn()
                .map_err(|err| format!("打开资源管理器失败: {err}"))?;
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", &path.to_string_lossy()])
            .spawn()
            .map_err(|err| format!("打开 Finder 失败: {err}"))?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let parent = path.parent().unwrap_or(path);
        open::that(parent).map_err(|err| format!("打开目录失败: {err}"))
    }
}

pub fn open_in_vscode(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut candidates = Vec::new();
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(Path::new(&local).join("Programs\\Microsoft VS Code\\Code.exe"));
        }
        for pf in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(dir) = std::env::var(pf) {
                candidates.push(Path::new(&dir).join("Microsoft VS Code\\Code.exe"));
            }
        }
        if let Some(exe) = candidates.into_iter().find(|p| p.is_file()) {
            std::process::Command::new(exe)
                .arg(path)
                .spawn()
                .map_err(|err| format!("启动 VS Code 失败: {err}"))?;
            return Ok(());
        }
        // Fallback to `code.cmd` on PATH (custom install locations / portable VS Code).
        if std::process::Command::new("cmd")
            .args(["/C", "code"])
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
        Err("未检测到 VS Code 安装路径".to_string())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("code")
            .arg(path)
            .spawn()
            .map_err(|err| format!("启动 VS Code 失败: {err}"))?;
        Ok(())
    }
}

pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|err| format!("剪贴板不可用: {err}"))?;
    cb.set_text(text.to_string())
        .map_err(|err| format!("复制失败: {err}"))
}

/// Windows per-session single-instance named mutex guard; returns `None` if
/// another LMCODE Native Desktop instance is already running in this user session.
#[cfg(windows)]
pub struct SingleInstanceGuard {
    handle: isize,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        use std::ffi::c_void;
        const ERROR_ALREADY_EXISTS: u32 = 183;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(
                attrs: *mut c_void,
                initial_owner: i32,
                name: *const u16,
            ) -> *mut c_void;
            fn GetLastError() -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        let name: Vec<u16> = "Local\\LMcodeNativeDesktopMutex\0".encode_utf16().collect();
        unsafe {
            let handle = CreateMutexW(std::ptr::null_mut(), 1, name.as_ptr());
            if handle.is_null() {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self {
                handle: handle as isize,
            })
        }
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            }
            unsafe {
                CloseHandle(self.handle as *mut std::ffi::c_void);
            }
            self.handle = 0;
        }
    }
}
