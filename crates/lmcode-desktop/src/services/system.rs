//! OS-level integrations: single-instance guard, system tray, global
//! hotkeys (`Ctrl+Shift+L` / `Ctrl+Shift+M`), file/URL open, Explorer reveal,
//! and VS Code launch.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager};
use tokio::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemAction {
    ShowWindow,
    MinimizeWindow,
    NewSession,
    NewWindow,
    OpenSettings,
    QuitApp,
}

/// Receiving half of the tray/hotkey action channel. The OS event handlers
/// registered in [`NativeOsHandles::init`] push actions here; the iced boot
/// task takes it once and turns it into a push-driven event stream, so no
/// polling timer is needed to notice tray clicks or global shortcuts.
static ACTION_RX: OnceLock<Mutex<Option<mpsc::UnboundedReceiver<SystemAction>>>> = OnceLock::new();

/// Take the tray/hotkey action stream receiver (available after [`NativeOsHandles::init`]).
pub fn take_action_receiver() -> Option<mpsc::UnboundedReceiver<SystemAction>> {
    ACTION_RX
        .get()
        .and_then(|slot| slot.lock().ok())
        .and_then(|mut slot| slot.take())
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
    pub menu_new_window_id: Option<String>,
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
            menu_new_window_id: None,
            menu_settings_id: None,
            menu_quit_id: None,
        };

        // System tray with native menu
        if let Ok(icon) = load_tray_icon() {
            let menu = Menu::new();
            let show_item = MenuItem::new("显示 LMCODE", true, None);
            let new_item = MenuItem::new("新建对话", true, None);
            let new_win_item = MenuItem::new("新建窗口", true, None);
            let settings_item = MenuItem::new("设置", true, None);
            let quit_item = MenuItem::new("退出", true, None);
            let _ = menu.append(&show_item);
            let _ = menu.append(&new_item);
            let _ = menu.append(&new_win_item);
            let _ = menu.append(&settings_item);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&quit_item);

            handles.menu_show_id = Some(show_item.id().0.clone());
            handles.menu_new_id = Some(new_item.id().0.clone());
            handles.menu_new_window_id = Some(new_win_item.id().0.clone());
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

        // Push tray/hotkey events into the action channel instead of being
        // polled from the UI timer. `set_event_handler` replaces the global
        // event channels (they can only be installed once per process).
        let (action_tx, action_rx) = mpsc::unbounded_channel::<SystemAction>();
        let _ = ACTION_RX.set(Mutex::new(Some(action_rx)));
        let menu_routes = [
            (handles.menu_show_id.clone(), SystemAction::ShowWindow),
            (handles.menu_new_id.clone(), SystemAction::NewSession),
            (handles.menu_new_window_id.clone(), SystemAction::NewWindow),
            (handles.menu_settings_id.clone(), SystemAction::OpenSettings),
            (handles.menu_quit_id.clone(), SystemAction::QuitApp),
        ];
        let menu_tx = action_tx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let id = event.id.0.as_str();
            if let Some((_, action)) = menu_routes
                .iter()
                .find(|(menu_id, _)| menu_id.as_deref() == Some(id))
            {
                let _ = menu_tx.send(*action);
            }
        }));
        let show_hotkey_id = handles.show_hotkey_id;
        let minimize_hotkey_id = handles.minimize_hotkey_id;
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state != global_hotkey::HotKeyState::Pressed {
                return;
            }
            if Some(event.id) == show_hotkey_id {
                let _ = action_tx.send(SystemAction::ShowWindow);
            } else if Some(event.id) == minimize_hotkey_id {
                let _ = action_tx.send(SystemAction::MinimizeWindow);
            }
        }));

        handles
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
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err("仅允许打开 http:// 或 https:// 链接".to_string());
    }
    open::that(trimmed).map_err(|err| format!("无法打开链接: {err}"))
}

fn is_dangerous_executable(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    #[cfg(windows)]
    {
        ext.is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "exe"
                    | "bat"
                    | "cmd"
                    | "com"
                    | "msi"
                    | "msp"
                    | "msix"
                    | "appx"
                    | "ps1"
                    | "ps1xml"
                    | "vbs"
                    | "vbe"
                    | "js"
                    | "jse"
                    | "wsf"
                    | "wsh"
                    | "hta"
                    | "lnk"
                    | "url"
                    | "chm"
                    | "jar"
                    | "msc"
                    | "inf"
                    | "scf"
                    | "sct"
                    | "ocx"
                    | "appref-ms"
                    | "diagcab"
                    | "scr"
                    | "pif"
                    | "reg"
                    | "cpl"
                    | "py"
                    | "pyw"
                    | "sh"
                    | "iso"
                    | "vhd"
                    | "vhdx"
            )
        })
    }
    #[cfg(not(windows))]
    {
        if ext.as_deref().is_some_and(|ext| {
            matches!(
                ext,
                "command"
                    | "sh"
                    | "bash"
                    | "zsh"
                    | "app"
                    | "workflow"
                    | "applescript"
                    | "scpt"
                    | "desktop"
                    | "appimage"
                    | "jar"
                    | "py"
                    | "rb"
                    | "pl"
            )
        }) {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path)
                && meta.is_file()
                && (meta.permissions().mode() & 0o111 != 0)
            {
                return true;
            }
        }
        false
    }
}

/// Safely open a local file or directory. Executable/script files (including
/// symlinks targeting executables or UNC paths) are revealed in the OS file
/// manager instead of directly executed, returning `Ok(Some(notice))`.
pub fn open_local_path(path: &Path) -> Result<Option<String>, String> {
    if crate::services::open_target::is_unsafe_remote_or_unc(&path.to_string_lossy()) {
        return Err("已拦截不安全的远程/UNC 路径".to_string());
    }
    #[cfg(windows)]
    let normalized = std::path::PathBuf::from(path.to_string_lossy().replace('/', "\\"));
    #[cfg(not(windows))]
    let normalized = path.to_path_buf();

    if !normalized.exists() {
        return Err(format!("路径不存在: {}", normalized.display()));
    }
    let resolved_target = std::fs::canonicalize(&normalized).ok();
    if let Some(ref target) = resolved_target {
        let raw_target = target.to_string_lossy();
        let stripped = raw_target
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| raw_target.strip_prefix(r"\\?\").map(str::to_string))
            .unwrap_or_else(|| raw_target.into_owned());
        if crate::services::open_target::is_unsafe_remote_or_unc(&stripped) {
            return Err("已拦截指向不安全远程/UNC 路径的符号链接".to_string());
        }
    }
    let target_is_dangerous = resolved_target
        .as_deref()
        .is_some_and(|t| t.is_file() && is_dangerous_executable(t));
    if (normalized.is_file() && is_dangerous_executable(&normalized)) || target_is_dangerous {
        reveal_in_file_manager(&normalized)?;
        return Ok(Some(format!(
            "出于安全考虑，已在资源管理器中定位可执行文件：{}",
            normalized
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("文件")
        )));
    }
    open::that(&normalized)
        .map(|()| None)
        .map_err(|err| format!("无法打开路径 {}: {err}", normalized.display()))
}

pub fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    if crate::services::open_target::is_unsafe_remote_or_unc(&path.to_string_lossy()) {
        return Err("已拦截不安全的远程/UNC 路径".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        let target = if abs.exists() {
            abs
        } else if let Some(parent) = abs.parent().filter(|p| p.exists()) {
            parent.to_path_buf()
        } else {
            return Err(format!("路径不存在: {}", abs.display()));
        };
        let mut normalized = target.to_string_lossy().replace('/', "\\");
        while normalized.len() > 3 && normalized.ends_with('\\') {
            normalized.pop();
        }
        if target.is_dir() {
            std::process::Command::new("explorer.exe")
                .arg(&normalized)
                .spawn()
                .map_err(|err| format!("打开资源管理器失败: {err}"))?;
        } else {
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
        if !path.exists() {
            return Err(format!("路径不存在: {}", path.display()));
        }
        std::process::Command::new("open")
            .args(["-R", &path.to_string_lossy()])
            .spawn()
            .map_err(|err| format!("打开 Finder 失败: {err}"))?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if !path.exists() {
            return Err(format!("路径不存在: {}", path.display()));
        }
        let parent = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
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
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                candidates.push(dir.join("Code.exe"));
                candidates.push(dir.join("code.cmd"));
            }
        }
        if let Some(exe) = candidates.into_iter().find(|p| p.is_file()) {
            std::process::Command::new(exe)
                .arg(path)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|err| format!("启动 VS Code 失败: {err}"))?;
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

/// Read plain text from the OS clipboard (used by the composer context menu's
/// Paste action, which must work even when the text editor is not focused).
pub fn read_clipboard_text() -> Result<String, String> {
    let mut cb = arboard::Clipboard::new().map_err(|err| format!("剪贴板不可用: {err}"))?;
    cb.get_text()
        .map_err(|err| format!("读取剪贴板失败: {err}"))
}

/// Spawn a clean independent LMCODE Native Desktop window (Claude Desktop / VS Code
/// multi-window workflow), optionally pre-focused on `work_dir`.
pub fn spawn_new_window(work_dir: Option<&Path>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|err| format!("无法定位当前程序: {err}"))?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(dir) = work_dir
        && !dir.as_os_str().is_empty()
    {
        cmd.arg("--work-dir").arg(dir);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|err| format!("启动新窗口失败: {err}"))
}
