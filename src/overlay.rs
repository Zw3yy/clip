//! The settings panel. Runs as its own short-lived process, so it costs nothing while closed
//! and can't disturb the recorder. Talks to the recorder through window messages.
use crate::config::{Codec, Config, Settings, Source, Track, ffmpeg_path};
use crate::hotkey::{Hotkey, Listener};
use crate::{CLASS, OVERLAY_MUTEX, OVERLAY_TITLE, REPLAY, RESTART, hide_from_capture, WM_HOTKEYS, WM_STATUS, audio, clips_dir, settings_path, shell_open};
use eframe::egui::{self, *};
use eframe::{Frame as AppFrame, NativeOptions};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CreateMutexW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::HSTRING;

const WIDTH: f32 = 340.0;
const ROW: f32 = 30.0;
const MIN_TRACKS: usize = 3;

const BG: Color32 = Color32::from_rgb(22, 24, 27);
const FIELD: Color32 = Color32::from_rgb(40, 43, 48);
const HOVER: Color32 = Color32::from_rgb(54, 58, 64);
const LINE: Color32 = Color32::from_rgb(52, 56, 62);
const TEXT: Color32 = Color32::from_rgb(234, 236, 238);
const DIM: Color32 = Color32::from_rgb(158, 164, 172);
const ACCENT: Color32 = Color32::from_rgb(90, 200, 70);
const RED: Color32 = Color32::from_rgb(240, 90, 80);
const AMBER: Color32 = Color32::from_rgb(240, 180, 70);

/// What the background thread finds.
enum Found {
    Clips(Vec<Clip>),
    Sources { mics: Vec<String>, apps: Vec<String> },
}

struct Clip {
    path: PathBuf,
    age: Duration,
    image: Option<ColorImage>,
}

struct Thumb {
    path: PathBuf,
    age: Duration,
    texture: Option<TextureHandle>,
}

struct Status {
    recording: bool,
    replay_on: bool,
    capturing: bool,
    mb: usize,
}

struct Overlay {
    hwnd: HWND,
    previous: HWND, // what had focus before, usually the game
    saved: Settings,
    edit: Settings,
    max_buffer_mb: usize,
    rx: Receiver<Found>,
    clips: Option<Vec<Thumb>>,
    mics: Vec<String>,
    apps: Vec<String>,
    status: Option<Status>,
    next_status: Instant,
    applied: Option<Instant>,
    error: Option<String>,
    /// Which hotkey row is waiting for a key press.
    listening: Option<(usize, Listener)>,
    key_error: Option<String>,
}

pub fn run() {
    let _mutex = unsafe { CreateMutexW(None, false, OVERLAY_MUTEX) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }
    let previous = unsafe { GetForegroundWindow() };
    let cfg = match Config::load(&settings_path()) {
        Ok(c) => c,
        Err(e) => return crate::error_box(&format!("There is a problem in the settings file:\n\n{e}")),
    };
    let options = NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(unsafe { OVERLAY_TITLE.to_string() }.unwrap_or_default())
            .with_decorations(false)
            .with_resizable(false)
            .with_taskbar(false)
            .with_always_on_top()
            .with_inner_size([WIDTH, 800.0])
            .with_position([0.0, 0.0]),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Clip",
        options,
        Box::new(move |cc| {
            let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Win32(h)) => HWND(h.hwnd.get() as _),
                _ => return Err("no window".into()),
            };
            place_window(hwnd, previous);
            style(&cc.egui_ctx);
            let (tx, rx) = channel();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || scan(tx, ctx));
            let saved = cfg.settings();
            let mut o = Overlay {
                hwnd,
                previous,
                edit: saved.clone(),
                saved,
                max_buffer_mb: cfg.max_buffer_mb,
                rx,
                clips: None,
                mics: Vec::new(),
                apps: Vec::new(),
                status: None,
                next_status: Instant::now(),
                applied: None,
                error: None,
                listening: None,
                key_error: None,
            };
            o.pad_tracks();
            Ok(Box::new(o))
        }),
    );
    if let Err(e) = result {
        crate::error_box(&format!("The overlay could not start: {e}"));
    }
}

/// Left edge, full height, on the monitor being used. Physical pixels.
fn place_window(hwnd: HWND, previous: HWND) {
    unsafe {
        let monitor = MonitorFromWindow(previous, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let r = info.rcMonitor;
        let at = |flags| {
            let scale = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32 / 96.0;
            let width = (WIDTH * scale).round() as i32;
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), r.left, r.top, width, r.bottom - r.top, flags);
        };
        at(SWP_NOACTIVATE);
        at(SWP_NOACTIVATE); // again, in case the first move changed the scale
        // Windows 11 otherwise adds rounded corners and a coloured outline.
        let set = |attribute, v: u32| {
            let _ = DwmSetWindowAttribute(hwnd, attribute, &raw const v as _, size_of::<u32>() as u32);
        };
        set(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0 as u32);
        set(DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
        hide_from_capture(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn style(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    if let Ok(data) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts.font_data.insert("segoe".into(), FontData::from_owned(data).into());
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(Theme::Dark);
    ctx.all_styles_mut(|s| {
        s.override_font_id = Some(FontId::proportional(15.0));
        s.spacing.item_spacing = vec2(8.0, 8.0);
        s.spacing.button_padding = vec2(10.0, 5.0);
        s.spacing.interact_size.y = ROW;
        let v = &mut s.visuals;
        v.panel_fill = BG;
        v.window_fill = FIELD;
        v.extreme_bg_color = FIELD;
        v.override_text_color = Some(TEXT);
        v.selection.bg_fill = Color32::from_rgb(50, 105, 42);
        v.selection.stroke = Stroke::new(1.0, TEXT);
        let w = &mut v.widgets;
        for (state, fill, edge) in [
            (&mut w.inactive, FIELD, LINE),
            (&mut w.hovered, HOVER, DIM),
            (&mut w.active, HOVER, ACCENT),
            (&mut w.open, HOVER, ACCENT),
        ] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::new(1.0, edge);
            state.expansion = 0.0;
        }
    });
}

/// Background thread: newest clips, microphones and programs playing sound.
fn scan(tx: Sender<Found>, ctx: Context) {
    let _ = wasapi::initialize_mta().ok();
    let mut shown: Option<Vec<PathBuf>> = None;
    loop {
        if let Ok(cfg) = Config::load(&settings_path()) {
            let newest = newest_clips(&clips_dir(&cfg));
            let paths: Vec<_> = newest.iter().map(|(_, p)| p.clone()).collect();
            if shown.as_ref() != Some(&paths) {
                let clips = newest
                    .into_iter()
                    .map(|(time, path)| Clip {
                        age: time.elapsed().unwrap_or_default(),
                        image: thumbnail(&cfg.misc.ffmpeg, &path),
                        path,
                    })
                    .collect();
                shown = Some(paths);
                if tx.send(Found::Clips(clips)).is_err() {
                    return;
                }
            }
        }
        let (mics, apps) = audio::list_sources();
        if tx.send(Found::Sources { mics, apps }).is_err() {
            return;
        }
        ctx.request_repaint();
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn newest_clips(dir: &Path) -> Vec<(SystemTime, PathBuf)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by(|a, b| b.cmp(a));
    // Exclusive access fails while a file is still being written.
    let finished = |p: &Path| std::fs::File::options().read(true).share_mode(0).open(p).is_ok();
    files.into_iter().filter(|(_, p)| finished(p)).take(2).collect()
}

fn thumbnail(ffmpeg: &str, clip: &Path) -> Option<ColorImage> {
    const SIZE: [usize; 2] = [320, 180];
    let grab = |seek: &[&str]| {
        let out = Command::new(ffmpeg_path(ffmpeg))
            .args(["-loglevel", "error"])
            .args(seek)
            .arg("-i")
            .arg(clip)
            .args(["-map", "0:v:0", "-frames:v", "1", "-vf"])
            .arg("scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:-1:-1")
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .ok()?;
        (out.stdout.len() == SIZE[0] * SIZE[1] * 4).then_some(out.stdout)
    };
    // Near the end, because that is what made someone press save.
    let rgba = grab(&["-sseof", "-3"]).or_else(|| grab(&[]))?;
    Some(ColorImage::from_rgba_unmultiplied(SIZE, &rgba))
}

fn recorder() -> Option<HWND> {
    unsafe { FindWindowW(CLASS, None) }.ok()
}

fn ask_recorder(msg: u32, wparam: usize, timeout_ms: u32) -> Option<usize> {
    let mut answer = 0;
    let (w, none) = (recorder()?, LPARAM(0));
    unsafe {
        SendMessageTimeoutW(w, msg, WPARAM(wparam), none, SMTO_ABORTIFHUNG, timeout_ms, Some(&mut answer))
    };
    Some(answer)
}

fn query_status() -> Option<Status> {
    let v = ask_recorder(WM_STATUS, 0, 50)?;
    (v & 1 != 0).then_some(Status {
        recording: v & 2 != 0,
        replay_on: v & 4 != 0,
        capturing: v & 8 != 0,
        mb: v >> 8,
    })
}

fn age_text(age: Duration) -> String {
    match age.as_secs() / 60 {
        0 => "just now".into(),
        m @ 1..60 => format!("{m} min ago"),
        m @ 60..1440 => format!("{} h ago", m / 60),
        m => format!("{} d ago", m / 1440),
    }
}

fn heading(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(19.0));
}

/// A label on the left and one control filling the rest.
fn row(ui: &mut Ui, label: &str, label_width: f32, add: impl FnOnce(&mut Ui, Vec2)) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(label_width, ROW), Sense::hover());
        ui.painter().text(r.left_center(), Align2::LEFT_CENTER, label, FontId::proportional(15.0), DIM);
        let size = vec2(ui.available_width(), ROW);
        add(ui, size);
    });
}

fn combo(ui: &mut Ui, id: &str, width: f32, text: String, add: impl FnOnce(&mut Ui)) {
    ComboBox::from_id_salt(id)
        .width(width)
        .height(420.0)
        .truncate()
        .selected_text(text)
        .show_ui(ui, |ui| add(ui));
}

impl Overlay {
    fn pad_tracks(&mut self) {
        let n = self.edit.tracks.len().max(MIN_TRACKS);
        self.edit.tracks.resize(n, None);
        self.saved.tracks.resize(n, None);
    }

    fn close(&self, ctx: &Context) {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn receive(&mut self, ctx: &Context) {
        while let Ok(found) = self.rx.try_recv() {
            match found {
                Found::Sources { mics, apps } => (self.mics, self.apps) = (mics, apps),
                Found::Clips(clips) => {
                    let load = |c: Clip| Thumb {
                        texture: c.image.map(|i| {
                            ctx.load_texture(c.path.to_string_lossy(), i, TextureOptions::LINEAR)
                        }),
                        path: c.path,
                        age: c.age,
                    };
                    self.clips = Some(clips.into_iter().map(load).collect());
                }
            }
        }
        if Instant::now() >= self.next_status {
            self.status = query_status();
            self.next_status = Instant::now() + Duration::from_millis(500);
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn apply(&mut self) -> Result<(), String> {
        let ffmpeg_works = Command::new(ffmpeg_path(&self.edit.ffmpeg))
            .arg("-version")
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout.starts_with(b"ffmpeg"));
        if !ffmpeg_works {
            return Err(if self.edit.ffmpeg == "ffmpeg" {
                "FFmpeg was not found in PATH.".into()
            } else {
                "The chosen file is not a working FFmpeg.".into()
            });
        }
        let path = settings_path();
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let text = self.edit.write_into(&text)?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        self.saved = self.edit.clone();
        if let Some(w) = recorder() {
            let _ = unsafe { PostMessageW(Some(w), WM_COMMAND, WPARAM(RESTART), LPARAM(0)) };
            self.applied = Some(Instant::now());
        }
        Ok(())
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            heading(ui, "Recent clips");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (r, x) = ui.allocate_exact_size(Vec2::splat(ROW), Sense::click());
                if x.hovered() {
                    ui.painter().rect_filled(r, 4.0, HOVER);
                }
                let (c, stroke) = (r.shrink(10.0), Stroke::new(1.8, TEXT));
                ui.painter().line_segment([c.left_top(), c.right_bottom()], stroke);
                ui.painter().line_segment([c.right_top(), c.left_bottom()], stroke);
                if x.on_hover_text("Close (Esc)").clicked() {
                    self.close(ui.ctx());
                }
            });
        });
        let restarting = self.applied.is_some_and(|t| t.elapsed() < Duration::from_secs(6));
        let (color, text) = match &self.status {
            Some(s) if s.recording && s.replay_on => (RED, "Recording".to_string()),
            Some(s) if s.recording => (RED, "Recording, replay buffer off".into()),
            Some(s) if !s.replay_on => (DIM, "Replay buffer is off".into()),
            Some(s) if s.capturing => (ACCENT, format!("Replay ready, {} MB in memory", s.mb)),
            None if !restarting => (AMBER, "Clip is not running".into()),
            _ => (AMBER, "Starting capture...".into()),
        };
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.0, color);
            ui.label(RichText::new(text).size(13.0).color(DIM));
            let Some(status) = &mut self.status else { return };
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (text, tip) = if status.replay_on {
                    ("Turn off", "Stop keeping replays. Empties the buffer.")
                } else {
                    ("Turn on", "Start keeping replays")
                };
                let button = Button::new(RichText::new(text).size(13.0)).min_size(vec2(70.0, 24.0));
                if ui.add(button).on_hover_text(tip).clicked()
                    && let Some(w) = recorder()
                {
                    let _ = unsafe { PostMessageW(Some(w), WM_COMMAND, WPARAM(REPLAY), LPARAM(0)) };
                    status.replay_on = !status.replay_on;
                    self.next_status = Instant::now() + Duration::from_millis(300);
                }
            });
        });
    }

    fn recent(&mut self, ui: &mut Ui) {
        let gap = ui.spacing().item_spacing.x;
        let w = (ui.available_width() - gap) / 2.0;
        let mut open = None;
        ui.horizontal_top(|ui| {
            for i in 0..2 {
                let clip = self.clips.as_ref().and_then(|c| c.get(i));
                ui.vertical(|ui| {
                    ui.set_width(w);
                    let sense = if clip.is_some() { Sense::click() } else { Sense::hover() };
                    let (r, resp) = ui.allocate_exact_size(vec2(w, w * 9.0 / 16.0), sense);
                    ui.painter().rect_filled(r, 4.0, FIELD);
                    let empty = match (&self.clips, clip) {
                        (None, _) => "Loading...",
                        (_, None) => "No clip yet",
                        (_, Some(c)) if c.texture.is_none() => "No preview",
                        _ => "",
                    };
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, empty, FontId::proportional(13.0), DIM);
                    let Some(clip) = clip else { return };
                    if let Some(t) = &clip.texture {
                        Image::new((t.id(), r.size())).corner_radius(4.0).paint_at(ui, r);
                    }
                    let edge = if resp.hovered() { ACCENT } else { LINE };
                    ui.painter().rect_stroke(r, 4.0, Stroke::new(1.0, edge), StrokeKind::Inside);
                    let name = clip.path.file_stem().unwrap_or_default().to_string_lossy();
                    let kind = name.split(' ').next().unwrap_or_default();
                    ui.label(RichText::new(format!("{kind}, {}", age_text(clip.age))).size(12.5).color(DIM));
                    if resp.on_hover_text(format!("Play {name}")).clicked() {
                        open = Some(clip.path.clone());
                    }
                });
            }
        });
        if let Some(path) = open {
            shell_open(&HSTRING::from(path.as_path()), &HSTRING::new());
            self.previous = HWND::default(); // let the player keep focus
            self.close(ui.ctx());
        }
    }

    fn settings(&mut self, ui: &mut Ui, frame: &AppFrame) {
        const LABEL: f32 = 70.0;
        let e = &mut self.edit;
        row(ui, "FFmpeg", LABEL, |ui, size| {
            let in_path = e.ffmpeg == "ffmpeg";
            let text = if in_path { "PATH".into() } else { e.ffmpeg.clone() };
            combo(ui, "ffmpeg", size.x, text, |ui| {
                if ui.selectable_label(in_path, "PATH").clicked() {
                    e.ffmpeg = "ffmpeg".into();
                }
                if ui.selectable_label(!in_path, "Choose ffmpeg.exe...").clicked()
                    && let Some(p) =
                        rfd::FileDialog::new().set_parent(frame).add_filter("ffmpeg.exe", &["exe"]).pick_file()
                {
                    e.ffmpeg = p.to_string_lossy().into();
                }
            });
        });
        row(ui, "Codec", LABEL, |ui, size| {
            let name = |c| if c == Codec::H264 { "NVENC H.264" } else { "NVENC HEVC" };
            combo(ui, "codec", size.x, name(e.codec).into(), |ui| {
                for (c, hint) in [(Codec::H264, "plays everywhere"), (Codec::Hevc, "better quality per MB")] {
                    ui.selectable_value(&mut e.codec, c, format!("{} ({hint})", name(c)));
                }
            });
        });
        row(ui, "Save to", LABEL, |ui, size| {
            let text = if e.output_dir.is_empty() { r"Videos\Clip" } else { &e.output_dir };
            let button = Button::new(text).truncate().min_size(size);
            if ui.add_sized(size, button).on_hover_text("Choose a folder").clicked()
                && let Some(p) = rfd::FileDialog::new().set_parent(frame).pick_folder()
            {
                e.output_dir = p.to_string_lossy().into();
            }
        });
        row(ui, "Seconds", LABEL, |ui, size| {
            ui.add_sized(size, DragValue::new(&mut e.replay_seconds).range(5..=1800).suffix(" s"));
        });
        row(ui, "Bitrate", LABEL, |ui, size| {
            ui.add_sized(size, DragValue::new(&mut e.bitrate_mbps).range(1..=200).suffix(" Mbps"));
        });
        let need = e.replay_seconds as usize * e.bitrate_mbps as usize / 8;
        let (color, text) = if need > self.max_buffer_mb {
            let fits = self.max_buffer_mb * 8 / e.bitrate_mbps as usize;
            let limit = self.max_buffer_mb;
            (AMBER, format!("The {limit} MB memory limit may cut replays to about {fits} s."))
        } else {
            (DIM, format!("Uses up to about {need} MB of memory."))
        };
        ui.label(RichText::new(text).size(13.0).color(color));
    }

    fn tracks(&mut self, ui: &mut Ui) {
        for (i, track) in self.edit.tracks.iter_mut().enumerate() {
            row(ui, &(i + 1).to_string(), 18.0, |ui, size| {
                let current = track.as_ref().map(|t| t.source.clone());
                let text = current.as_ref().map_or("None".into(), Source::label);
                combo(ui, &format!("track {i}"), size.x, text, |ui| {
                    let mut choice = |ui: &mut Ui, s: Option<Source>| {
                        let label = s.as_ref().map_or("None".into(), Source::label);
                        if ui.selectable_label(current == s, label).clicked() && current != s {
                            *track = s.map(|source| Track { name: source.label(), source });
                        }
                    };
                    choice(ui, None);
                    choice(ui, Some(Source::System));
                    choice(ui, Some(Source::Mic(None)));
                    for m in &self.mics {
                        choice(ui, Some(Source::Mic(Some(m.clone()))));
                    }
                    if !self.apps.is_empty() {
                        ui.separator();
                        ui.label(RichText::new("Programs using sound now").size(13.0).color(DIM));
                    }
                    for a in &self.apps {
                        choice(ui, Some(Source::App(a.clone())));
                        choice(ui, Some(Source::Except(a.clone())));
                    }
                });
            });
        }
    }

    fn stop_listening(&mut self) {
        if self.listening.take().is_some() {
            ask_recorder(WM_HOTKEYS, 1, 500);
        }
    }

    fn hotkeys(&mut self, ui: &mut Ui) {
        if let Some((i, listener)) = &mut self.listening {
            let i = *i;
            let pressed = listener.poll();
            let keys = &mut self.edit.hotkeys;
            let fields = [&mut keys.save_replay, &mut keys.toggle_recording, &mut keys.overlay];
            let taken = |key| (0..3).any(|j| j != i && Hotkey::parse(fields[j]) == Some(key));
            let result = match pressed {
                Some(Ok(key)) if taken(key) => Some(Err(format!("{key} is already used for another action."))),
                other => other,
            };
            let cancel = ui.input(|i| i.key_pressed(Key::Escape) || !i.focused);
            if let Some(result) = result {
                match result {
                    Ok(key) => {
                        *fields.into_iter().nth(i).unwrap() = key.to_string();
                        self.key_error = None;
                    }
                    Err(e) => self.key_error = Some(e),
                }
                self.stop_listening();
            } else if cancel {
                self.stop_listening();
            }
            ui.ctx().request_repaint_after(Duration::from_millis(15));
        }

        let keys = &self.edit.hotkeys;
        let rows = [
            ("Save replay", keys.save_replay.clone()),
            ("Record", keys.toggle_recording.clone()),
            ("Overlay", keys.overlay.clone()),
        ];
        for (i, (label, key)) in rows.into_iter().enumerate() {
            row(ui, label, 88.0, |ui, size| {
                let held = self.listening.as_ref().filter(|(n, _)| *n == i).map(|(_, l)| l.held());
                let button = match &held {
                    None => Button::new(key),
                    Some(held) => {
                        let text = if held.is_empty() { "Press keys..." } else { held };
                        Button::new(RichText::new(text).color(ACCENT)).stroke(Stroke::new(1.0, ACCENT))
                    }
                };
                let tip = if held.is_some() { "Esc to cancel" } else { "Click, then press the new keys" };
                if ui.add_sized(size, button).on_hover_text(tip).clicked() {
                    self.key_error = None;
                    self.stop_listening();
                    if held.is_none() {
                        // Otherwise pressing a current hotkey would trigger it.
                        ask_recorder(WM_HOTKEYS, 0, 500);
                        self.listening = Some((i, Listener::new()));
                    }
                }
            });
        }
        if let Some(e) = &self.key_error {
            ui.label(RichText::new(e).size(13.0).color(AMBER));
        }
    }

    fn footer(&mut self, ui: &mut Ui) {
        let recording = self.status.as_ref().is_some_and(|s| s.recording);
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).size(13.0).color(RED));
        }
        let note = if recording {
            "This stops and saves the current recording."
        } else {
            "This restarts capture and empties the replay buffer."
        };
        ui.label(RichText::new(note).size(13.0).color(DIM));
        let text = RichText::new("Apply").size(16.0).color(Color32::from_rgb(12, 24, 10));
        ui.horizontal(|ui| {
            let w = ui.available_width();
            if ui.add_sized([w - 98.0, 36.0], Button::new(text).fill(ACCENT)).clicked() {
                self.error = self.apply().err();
            }
            if ui.add_sized([90.0, 36.0], Button::new("Undo")).clicked() {
                self.edit = self.saved.clone();
                self.error = None;
                self.key_error = None;
            }
        });
    }
}

impl eframe::App for Overlay {
    fn ui(&mut self, ui: &mut Ui, frame: &mut AppFrame) {
        let ctx = ui.ctx().clone();
        self.receive(&ctx);
        if ctx.input(|i| i.viewport().close_requested()) {
            self.stop_listening();
            // Hand focus back to the game, unless the user already moved on.
            unsafe {
                if GetForegroundWindow() == self.hwnd && !self.previous.is_invalid() {
                    let _ = SetForegroundWindow(self.previous);
                }
            }
            return;
        }
        // Esc first closes an open list or leaves a field, then the panel.
        let busy = self.listening.is_some()
            || Popup::is_any_open(&ctx) || ctx.memory(|m| m.focused().is_some());
        if !busy && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.close(&ctx);
        }

        let margin = egui::Frame::new().fill(BG).inner_margin(Margin::symmetric(16, 12));
        if self.edit != self.saved {
            Panel::bottom("apply").frame(margin).resizable(false).show(ui, |ui| self.footer(ui));
        }
        CentralPanel::default().frame(margin).show(ui, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                self.header(ui);
                self.recent(ui);
                ui.separator();
                heading(ui, "Settings");
                self.settings(ui, frame);
                ui.separator();
                heading(ui, "Audio tracks");
                self.tracks(ui);
                ui.separator();
                heading(ui, "Hotkeys");
                self.hotkeys(ui);
            });
        });
    }
}
