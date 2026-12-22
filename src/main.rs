//! Tray icon, hotkeys and startup.
#![cfg_attr(not(test), windows_subsystem = "windows")]
mod audio;
mod config;
mod engine;
mod hotkey;
#[macro_use]
mod lang;
mod overlay;
mod ring;
mod toast;

use config::{Config, Hotkeys};
use engine::Engine;
use hotkey::Hotkey;
use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, PCWSTR, w};

// Development builds use other names, so they can run beside the real one.
const fn name(release: PCWSTR, dev: PCWSTR) -> PCWSTR {
    if cfg!(debug_assertions) { dev } else { release }
}
pub const CLASS: PCWSTR = name(w!("ClipRecorderWindow"), w!("ClipRecorderWindowDev"));
const MUTEX: PCWSTR = name(w!("ClipRecorderInstance"), w!("ClipRecorderInstanceDev"));
pub const OVERLAY_TITLE: PCWSTR = name(w!("Clip overlay panel"), w!("Clip overlay panel dev"));
pub const OVERLAY_MUTEX: PCWSTR = name(w!("ClipOverlayInstance"), w!("ClipOverlayInstanceDev"));
const WM_TRAY: u32 = WM_APP + 1;
/// Asks the recorder for its state; see the answer's bits in `wndproc`.
pub const WM_STATUS: u32 = WM_APP + 2;
/// Turns the hotkeys off (wparam 0) or on (1), so the overlay can listen for a new one.
pub const WM_HOTKEYS: u32 = WM_APP + 3;

/// Says that the engine has something to show.
const WM_NOTICE: u32 = WM_APP + 4;

/// Set for the new instance on restart if the replay buffer was turned off.
const REPLAY_OFF: &str = "CLIP_REPLAY_OFF";

/// The main window, for other threads.
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static HOTKEYS_OFF: AtomicBool = AtomicBool::new(false);

const SAVE: usize = 1;
const RECORD: usize = 2;
pub const REPLAY: usize = 3;
const FOLDER: usize = 4;
const SETTINGS: usize = 5;
const AUTOSTART: usize = 6;
pub const RESTART: usize = 7;
const QUIT: usize = 8;
const OVERLAY: usize = 9;
/// The overlay applied settings that don't need a restart: language, sounds, notifications.
pub const RELOAD: usize = 10;
const OVERLAY_SETTINGS: usize = 11;

const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");

struct App {
    engine: Arc<Engine>,
    icons: [HICON; 3], // off, ready, recording
    taskbar_created: u32,
    mutex: HANDLE,
}

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });

fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Clip")
}

pub fn settings_path() -> PathBuf {
    data_dir().join("config.toml")
}

pub fn clips_dir(cfg: &Config) -> PathBuf {
    cfg.output_dir(known_folder(&FOLDERID_Videos))
}

pub fn log_file() -> Option<File> {
    static LOG: OnceLock<Option<File>> = OnceLock::new();
    LOG.get_or_init(|| {
        let path = data_dir().join("clip.log");
        if path.metadata().is_ok_and(|m| m.len() > 1 << 20) {
            let _ = std::fs::remove_file(&path);
        }
        File::options().create(true).append(true).open(path).ok()
    })
    .as_ref()
    .and_then(|f| f.try_clone().ok())
}

pub fn log(msg: &str) {
    let t = unsafe { GetLocalTime() };
    if let Some(mut f) = log_file() {
        // One write per line, because ffmpeg appends to the same file.
        let line = format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {msg}\n",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        );
        let _ = f.write_all(line.as_bytes());
    }
}

/// Makes the main thread show the engine's notices.
pub fn wake() {
    let w = HWND(WINDOW.load(Relaxed) as _);
    let _ = unsafe { PostMessageW(Some(w), WM_NOTICE, WPARAM(0), LPARAM(0)) };
}

/// Keeps one of our windows out of clips. CLIP_SHOW_IN_CAPTURE lets development builds
/// take screenshots of it.
pub fn hide_from_capture(hwnd: HWND) {
    if !cfg!(debug_assertions) || std::env::var_os("CLIP_SHOW_IN_CAPTURE").is_none() {
        let _ = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) };
    }
}

pub fn beep() {
    let _ = unsafe { MessageBeep(MB_OK) };
}

fn known_folder(id: &GUID) -> PathBuf {
    unsafe {
        let Ok(p) = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) else {
            return PathBuf::from(".");
        };
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as _));
        s.into()
    }
}

pub fn error_box(msg: &str) {
    unsafe { MessageBoxW(None, &HSTRING::from(msg), w!("Clip"), MB_ICONERROR) };
}

fn main() {
    lang::init("auto"); // until the settings are read
    // "clip.exe save" etc. control the running instance (shortcuts, Stream Deck...).
    if let Some(arg) = std::env::args().nth(1) {
        let cmd = match arg.as_str() {
            "save" => SAVE,
            "record" => RECORD,
            "replay" => REPLAY,
            "quit" => QUIT,
            "overlay" => OVERLAY,
            // started by toggle_overlay
            "overlay-window" => return overlay::run(std::env::args().nth(2).as_deref() == Some("settings")),
            _ => {
                let usage = t!("Usage", "Uso", "Uso");
                return error_box(&format!("{usage}: clip.exe [save | record | replay | overlay | quit]"));
            }
        };
        match unsafe { FindWindowW(CLASS, None) } {
            Ok(w) => {
                let _ = unsafe { PostMessageW(Some(w), WM_COMMAND, WPARAM(cmd), LPARAM(0)) };
            }
            Err(_) => std::process::exit(1),
        }
        return;
    }

    let mutex = unsafe { CreateMutexW(None, false, MUTEX) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // Already in the tray: show something, as opening a program should.
        if let Ok(w) = unsafe { FindWindowW(CLASS, None) } {
            let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
            let _ = unsafe { PostMessageW(Some(w), WM_COMMAND, WPARAM(OVERLAY), LPARAM(0)) };
        }
        return;
    }

    let _ = std::fs::create_dir_all(data_dir());
    let settings = settings_path();
    let first_run = !settings.exists();
    let cfg = match Config::load(&settings) {
        Ok(c) => c,
        Err(e) => {
            let problem = t!(
                "There is a problem in the settings file:",
                "Há um problema no arquivo de configurações:",
                "Hay un problema en el archivo de configuración:"
            );
            error_box(&format!("{problem}\n{}\n\n{e}", settings.display()));
            open_settings();
            return;
        }
    };
    lang::init(&cfg.misc.language);
    if let Err(e) = run(cfg, mutex.unwrap_or_default(), first_run) {
        error_box(&tf!("Clip could not start: {}", "O Clip não pôde iniciar: {}", "Clip no pudo iniciar: {}", e));
    }
}

fn run(cfg: Config, mutex: HANDLE, first_run: bool) -> windows::core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("Clip"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;

        WINDOW.store(hwnd.0 as isize, Relaxed);
        let problems = register_hotkeys(hwnd, &cfg.hotkeys);
        let dir = clips_dir(&cfg);
        let app = App {
            icons: [make_icon([130, 130, 130])?, make_icon([70, 200, 90])?, make_icon([60, 60, 235])?],
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            mutex,
            engine: Engine::start(cfg, dir, std::env::var_os(REPLAY_OFF).is_none()),
        };
        APP.with(|a| *a.borrow_mut() = Some(app));
        tray(hwnd, NIM_ADD, None);
        for p in problems {
            log(&p);
            tray(hwnd, NIM_MODIFY, Some(&p));
        }
        if first_run && let Some(e) = engine() {
            toast::show(toast::Notice {
                kind: toast::Kind::Saved,
                title: t!("Clip is running", "O Clip está aberto", "Clip está funcionando").into(),
                detail: tf!(
                    "{} opens the overlay. Clip stays in the tray.",
                    "{} abre o overlay. O Clip fica na bandeja do sistema.",
                    "{} abre el overlay. Clip se queda en la bandeja del sistema.",
                    e.cfg.hotkeys.overlay
                ),
            });
        }
        SetTimer(Some(hwnd), 1, 1000, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        tray(hwnd, NIM_DELETE, None);
        Ok(())
    }
}

fn engine() -> Option<Arc<Engine>> {
    APP.with(|a| a.borrow().as_ref().map(|a| a.engine.clone()))
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY | WM_COMMAND => command(hwnd, wp.0 & 0xffff),
        WM_TRAY => match lp.0 as u32 {
            WM_LBUTTONUP => toggle_overlay(false),
            WM_RBUTTONUP => menu(hwnd),
            _ => {}
        },
        WM_STATUS => {
            let Some(e) = engine() else { return LRESULT(0) };
            let bits = 1
                | (e.recording_since().is_some() as usize) << 1
                | (e.replay_on() as usize) << 2
                | (e.capturing() as usize) << 3
                | e.buffer_mb() << 8;
            return LRESULT(bits as isize);
        }
        WM_HOTKEYS => {
            if let Some(e) = engine()
                && HOTKEYS_OFF.swap(wp.0 == 0, Relaxed) != (wp.0 == 0)
            {
                if wp.0 == 0 {
                    unregister_hotkeys(hwnd);
                } else {
                    register_hotkeys(hwnd, &e.cfg.hotkeys);
                }
            }
        }
        WM_NOTICE => {
            if let Some(e) = engine()
                && let Some(latest) = e.take_notices().pop()
            {
                if e.notifications() {
                    toast::show(latest);
                } else if latest.kind == toast::Kind::Problem {
                    tray(hwnd, NIM_MODIFY, Some(&format!("{}: {}", latest.title, latest.detail)));
                }
            }
        }
        WM_TIMER => {
            if let Some(e) = engine() {
                // In case the overlay went away without turning them back on.
                if HOTKEYS_OFF.load(Relaxed) && overlay_window().is_none() {
                    HOTKEYS_OFF.store(false, Relaxed);
                    register_hotkeys(hwnd, &e.cfg.hotkeys);
                }
                e.watchdog();
                tray(hwnd, NIM_MODIFY, None);
            }
        }
        // Windows is shutting down: complete any recording first.
        WM_ENDSESSION if wp.0 != 0 => {
            if let Some(e) = engine() {
                e.shutdown();
            }
        }
        _ => {
            // Explorer restarted: put the icon back.
            if APP.with(|a| a.borrow().as_ref().is_some_and(|a| a.taskbar_created == msg)) {
                tray(hwnd, NIM_ADD, None);
            }
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
    }
    LRESULT(0)
}

fn command(hwnd: HWND, cmd: usize) {
    let Some(e) = engine() else { return };
    match cmd {
        SAVE => e.save_replay(),
        RECORD => e.toggle_recording(),
        REPLAY => e.toggle_replay(),
        FOLDER => {
            let _ = std::fs::create_dir_all(&e.dir);
            shell_open(&HSTRING::from(e.dir.as_path()), &HSTRING::new());
        }
        SETTINGS => open_settings(),
        OVERLAY => toggle_overlay(false),
        OVERLAY_SETTINGS => {
            close_overlay();
            toggle_overlay(true);
        }
        RELOAD => {
            if let Ok(cfg) = Config::load(&settings_path()) {
                lang::init(&cfg.misc.language);
                e.set_preferences(&cfg.misc);
            }
        }
        AUTOSTART => set_autostart(!autostart()),
        RESTART | QUIT => {
            e.shutdown();
            if cmd == RESTART {
                // Free what the new instance needs before starting it.
                unsafe {
                    unregister_hotkeys(hwnd);
                    if let Some(m) = APP.with(|a| a.borrow().as_ref().map(|a| a.mutex)) {
                        let _ = CloseHandle(m);
                    }
                }
                if let Ok(exe) = std::env::current_exe() {
                    let mut new = std::process::Command::new(exe);
                    new.env_remove(REPLAY_OFF);
                    if !e.replay_on() {
                        new.env(REPLAY_OFF, "1");
                    }
                    let _ = new.spawn();
                }
            } else {
                close_overlay();
            }
            unsafe { PostQuitMessage(0) };
            return;
        }
        _ => {}
    }
    tray(hwnd, NIM_MODIFY, None);
}

/// Returns what went wrong, if anything.
fn register_hotkeys(hwnd: HWND, keys: &Hotkeys) -> Vec<String> {
    let mut problems = Vec::new();
    for (id, text) in [(SAVE, &keys.save_replay), (RECORD, &keys.toggle_recording), (OVERLAY, &keys.overlay)] {
        let Some(key) = Hotkey::parse(text) else {
            problems.push(tf!(
                "Unknown hotkey \"{}\" in settings.",
                "Atalho desconhecido nas configurações: \"{}\".",
                "Atajo desconocido en la configuración: \"{}\".",
                text
            ));
            continue;
        };
        if unsafe { RegisterHotKey(Some(hwnd), id as i32, key.mods | MOD_NOREPEAT, key.vk) }.is_err() {
            problems.push(hotkey::taken_message(text));
        }
    }
    problems
}

fn unregister_hotkeys(hwnd: HWND) {
    for id in [SAVE, RECORD, OVERLAY] {
        let _ = unsafe { UnregisterHotKey(Some(hwnd), id as i32) };
    }
}

pub fn overlay_window() -> Option<HWND> {
    unsafe { FindWindowW(None, OVERLAY_TITLE) }.ok()
}

fn close_overlay() -> bool {
    let Some(w) = overlay_window() else { return false };
    let _ = unsafe { PostMessageW(Some(w), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    true
}

fn toggle_overlay(settings: bool) {
    if close_overlay() {
        return;
    }
    let mut overlay = std::process::Command::new(std::env::current_exe().unwrap_or_default());
    overlay.arg("overlay-window");
    if settings {
        overlay.arg("settings");
    }
    if let Ok(child) = overlay.spawn()
    {
        // Windows only lets it take focus if we, who got the key press, agree.
        let _ = unsafe { AllowSetForegroundWindow(child.id()) };
    }
}

pub fn shell_open(file: &HSTRING, args: &HSTRING) {
    unsafe { ShellExecuteW(None, w!("open"), file, args, None, SW_SHOWNORMAL) };
}

fn open_settings() {
    // .toml often has no program associated with it.
    let arg = format!("\"{}\"", settings_path().display());
    shell_open(&HSTRING::from("notepad.exe"), &HSTRING::from(arg));
}

fn menu(hwnd: HWND) {
    let Some(e) = engine() else { return };
    let check = |on| if on { MF_CHECKED } else { MF_UNCHECKED };
    let record = if e.recording_since().is_some() {
        t!("Stop recording", "Parar gravação", "Detener grabación")
    } else {
        t!("Start recording", "Iniciar gravação", "Iniciar grabación")
    };
    let keys = &e.cfg.hotkeys;
    let items = [
        (SAVE, format!("{}\t{}", t!("Save replay", "Salvar replay", "Guardar repetición"), keys.save_replay), MF_STRING),
        (RECORD, format!("{record}\t{}", keys.toggle_recording), MF_STRING),
        (REPLAY, t!("Replay buffer on", "Buffer de replay ligado", "Búfer de repetición activado").into(), check(e.replay_on())),
        (0, String::new(), MF_SEPARATOR),
        (OVERLAY, format!("{}\t{}", t!("Open overlay", "Abrir overlay", "Abrir overlay"), keys.overlay), MF_STRING),
        (FOLDER, t!("Open clips folder", "Abrir pasta dos clipes", "Abrir carpeta de clips").into(), MF_STRING),
        (OVERLAY_SETTINGS, t!("Settings", "Configurações", "Configuración").into(), MF_STRING),
        (SETTINGS, t!("Edit settings file", "Editar arquivo de configurações", "Editar archivo de configuración").into(), MF_STRING),
        (AUTOSTART, t!("Start with Windows", "Iniciar com o Windows", "Iniciar con Windows").into(), check(autostart())),
        (0, String::new(), MF_SEPARATOR),
        (RESTART, t!("Restart (apply settings)", "Reiniciar (aplicar configurações)", "Reiniciar (aplicar configuración)").into(), MF_STRING),
        (QUIT, t!("Quit", "Sair", "Salir").into(), MF_STRING),
    ];
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        for (id, text, flags) in items {
            let _ = AppendMenuW(m, flags, id, &HSTRING::from(text));
        }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(hwnd); // otherwise the menu won't close on click-away
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(m);
    }
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1; // keep the final zero
    for (d, c) in dst[..n].iter_mut().zip(s.encode_utf16()) {
        *d = c;
    }
}

fn tray(hwnd: HWND, action: NOTIFY_ICON_MESSAGE, balloon: Option<&str>) {
    let Some(e) = engine() else { return };
    let (icon, tip) = match e.recording_since() {
        Some(t) => {
            let s = t.elapsed().as_secs();
            let time = format!("{}:{:02}", s / 60, s % 60);
            (2, tf!("Clip: recording {}", "Clip: gravando {}", "Clip: grabando {}", time))
        }
        None if !e.replay_on() => (0, t!("Clip: replay buffer off", "Clip: buffer de replay desligado", "Clip: búfer de repetición desactivado").into()),
        None if !e.capturing() => (0, t!("Clip: starting capture...", "Clip: iniciando captura...", "Clip: iniciando captura...").into()),
        None => {
            let mb = e.buffer_mb();
            (1, tf!("Clip: replay ready ({} MB in memory)", "Clip: replay pronto ({} MB na memória)", "Clip: repetición lista ({} MB en memoria)", mb))
        }
    };
    let mut d = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: APP.with(|a| a.borrow().as_ref().map(|a| a.icons[icon]).unwrap_or_default()),
        ..Default::default()
    };
    copy_wide(&mut d.szTip, &tip);
    if let Some(text) = balloon {
        d.uFlags |= NIF_INFO;
        d.dwInfoFlags = NIIF_WARNING;
        copy_wide(&mut d.szInfoTitle, "Clip");
        copy_wide(&mut d.szInfo, text);
    }
    let _ = unsafe { Shell_NotifyIconW(action, &d) };
}

/// A filled circle with a white ring, in the given blue-green-red colour.
fn make_icon(bgr: [u8; 3]) -> windows::core::Result<HICON> {
    const N: i32 = 32;
    let mut px = Vec::with_capacity((N * N * 4) as usize);
    for i in 0..N * N {
        let (dx, dy) = ((i % N) as f32 - 15.5, (i / N) as f32 - 15.5);
        let r = (dx * dx + dy * dy).sqrt();
        let alpha = ((15.0 - r).clamp(0.0, 1.0) * 255.0) as u8;
        let c = if (8.5..10.5).contains(&r) { [255; 3] } else { bgr };
        px.extend([c[0], c[1], c[2], alpha]);
    }
    let mask = [0u8; (N * N / 8) as usize];
    unsafe { CreateIcon(None, N, N, 1, 32, mask.as_ptr(), px.as_ptr()) }
}

pub fn autostart() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("Clip"), RRF_RT_REG_SZ, None, None, None) }.is_ok()
}

pub fn set_autostart(on: bool) {
    unsafe {
        if !on {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("Clip"));
        } else if let Ok(exe) = std::env::current_exe() {
            let v: Vec<u16> = format!("\"{}\"\0", exe.display()).encode_utf16().collect();
            let size = (v.len() * 2) as u32;
            let data = Some(v.as_ptr() as *const _);
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("Clip"), REG_SZ.0, data, size);
        }
    }
}
