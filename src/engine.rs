//! Runs ffmpeg for capture + encoding, keeps the replay buffer, and writes files.
use crate::audio::{self, Epoch, Pipe};
use crate::config::{Codec, Config, Misc, ffmpeg_path};
use crate::{t, tf};
use crate::log;
use crate::toast::{Kind, Notice};
use crate::ring::{PACKET, Ring, Segment};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

/// ffmpeg pauses any source that gets 100 ms ahead of the slowest stream, and audio of a
/// silent track arrives later than that, so capture would lose frames. Encoding video with
/// timestamps this much too early (corrected before muxing) keeps it from being paused.
const VIDEO_SHIFT: f64 = 0.5;
/// The start of recordings' file names, in each language. Others are replays.
pub const RECORDING: [&str; 3] = ["Recording", "Gravação", "Grabación"];
/// How long the newest moments need to get through ffmpeg into the buffer.
const PIPELINE_DELAY: Duration = Duration::from_millis(800);

pub struct Engine {
    pub cfg: Config,
    pub dir: PathBuf,
    state: Mutex<State>,
    replay_on: AtomicBool,
    quitting: AtomicBool,
    child: Mutex<Option<Child>>,
    last_output: Mutex<Instant>,
    notices: Mutex<Vec<Notice>>,
    /// Can change while running; the rest of `cfg` needs a restart.
    sounds: AtomicBool,
    notifications: AtomicBool,
}

struct State {
    ring: Ring,
    recording: Option<Recording>,
}

struct Recording {
    tx: Sender<Segment>,
    writer: JoinHandle<()>,
    started: Instant,
}

impl Engine {
    pub fn start(cfg: Config, dir: PathBuf, replay_on: bool) -> Arc<Engine> {
        let ring = Ring::new(Duration::from_secs(cfg.replay_seconds), cfg.max_buffer_mb << 20);
        let engine = Arc::new(Engine {
            dir,
            state: Mutex::new(State { ring, recording: None }),
            replay_on: AtomicBool::new(replay_on),
            quitting: AtomicBool::new(false),
            child: Mutex::new(None),
            last_output: Mutex::new(Instant::now()),
            notices: Mutex::new(Vec::new()),
            sounds: AtomicBool::new(cfg.misc.sounds),
            notifications: AtomicBool::new(cfg.misc.notifications),
            cfg,
        });
        let e = engine.clone();
        thread::spawn(move || e.supervise());
        engine
    }

    pub fn replay_on(&self) -> bool {
        self.replay_on.load(Relaxed)
    }
    pub fn recording_since(&self) -> Option<Instant> {
        self.state.lock().unwrap().recording.as_ref().map(|r| r.started)
    }
    pub fn buffer_mb(&self) -> usize {
        self.state.lock().unwrap().ring.bytes() >> 20
    }
    pub fn capturing(&self) -> bool {
        self.child.lock().unwrap().is_some()
    }
    pub fn notifications(&self) -> bool {
        self.notifications.load(Relaxed)
    }
    pub fn set_preferences(&self, misc: &Misc) {
        self.sounds.store(misc.sounds, Relaxed);
        self.notifications.store(misc.notifications, Relaxed);
    }
    pub fn take_notices(&self) -> Vec<Notice> {
        std::mem::take(&mut self.notices.lock().unwrap())
    }
    fn notify(&self, kind: Kind, title: &str, detail: String) {
        self.notices.lock().unwrap().push(Notice { kind, title: title.into(), detail });
        crate::wake();
    }
    fn problem(&self, title: &str, detail: String) {
        log(&format!("{title}: {detail}"));
        self.notify(Kind::Problem, title, detail);
    }
    fn saved(&self, title: &str, path: &Path) {
        log(&format!("saved {}", path.display()));
        self.beep();
        self.notify(Kind::Saved, title, path.file_name().unwrap_or_default().to_string_lossy().into());
    }
    fn beep(&self) {
        if self.sounds.load(Relaxed) {
            crate::beep();
        }
    }

    fn wanted(&self) -> bool {
        !self.quitting.load(Relaxed) && (self.replay_on() || self.recording_since().is_some())
    }

    fn kill(&self) {
        if let Some(c) = self.child.lock().unwrap().as_mut() {
            let _ = c.kill();
        }
    }

    /// Called regularly: restarts ffmpeg if it stopped producing output.
    pub fn watchdog(&self) {
        if self.capturing() && self.last_output.lock().unwrap().elapsed() > Duration::from_secs(15) {
            log("no output from ffmpeg for 15 s, restarting it");
            self.kill();
        }
    }

    pub fn toggle_replay(&self) {
        self.replay_on.fetch_xor(true, Relaxed);
        if !self.replay_on() {
            self.state.lock().unwrap().ring.clear();
        }
        if !self.wanted() {
            self.kill();
        }
    }

    pub fn save_replay(self: &Arc<Self>) {
        let e = self.clone();
        thread::spawn(move || {
            thread::sleep(PIPELINE_DELAY);
            let segments = e.state.lock().unwrap().ring.snapshot(Instant::now());
            if segments.is_empty() || !e.replay_on() {
                return e.problem(
                    t!("Nothing to save", "Nada para salvar", "Nada que guardar"),
                    t!("The replay buffer is empty.", "O buffer de replay está vazio.", "El búfer de repetición está vacío.")
                        .into(),
                );
            }
            let path = e.new_file(t!("Replay", "Replay", "Repetición"));
            match e.remux(&path, false, segments.into_iter()) {
                Ok(()) => e.saved(t!("Replay saved", "Replay salvo", "Repetición guardada"), &path),
                Err(err) => e.problem(t!("Saving the replay failed", "Não foi possível salvar o replay", "No se pudo guardar la repetición"), err),
            }
        });
    }

    pub fn toggle_recording(self: &Arc<Self>) {
        if self.recording_since().is_some() {
            let e = self.clone();
            thread::spawn(move || {
                e.finish_recording();
                if !e.wanted() {
                    e.kill();
                }
            });
            return;
        }
        let (tx, rx) = channel::<Segment>();
        let e = self.clone();
        let path = self.new_file(RECORDING[crate::lang::current() as usize]);
        let writer = thread::spawn(move || {
            // Wait for data first, so failed captures don't leave empty files.
            let Ok(first) = rx.recv() else {
                return e.problem(
                    t!("Recording stopped", "Gravação parada", "Grabación detenida"),
                    t!("Nothing was recorded.", "Nada foi gravado.", "No se grabó nada.").into(),
                );
            };
            match e.remux(&path, true, std::iter::once(first).chain(rx.iter())) {
                Ok(()) => e.saved(t!("Recording saved", "Gravação salva", "Grabación guardada"), &path),
                Err(err) => {
                    e.problem(t!("Recording failed", "A gravação falhou", "La grabación falló"), err);
                    // Show as stopped, unless a newer recording has already begun.
                    let mut st = e.state.lock().unwrap();
                    let me = thread::current().id();
                    if st.recording.as_ref().is_some_and(|r| r.writer.thread().id() == me) {
                        st.recording = None;
                    }
                }
            }
        });
        self.state.lock().unwrap().recording = Some(Recording { tx, writer, started: Instant::now() });
        self.beep();
        let key = &self.cfg.hotkeys.toggle_recording;
        let stop = tf!("{} to stop", "{} para parar", "{} para detener", key);
        self.notify(Kind::Recording, t!("Recording started", "Gravação iniciada", "Grabación iniciada"), stop);
    }

    /// Stops the recording, if any, and waits until its file is complete.
    fn finish_recording(&self) {
        if self.recording_since().is_none() {
            return;
        }
        thread::sleep(PIPELINE_DELAY);
        let rec = {
            let mut st = self.state.lock().unwrap();
            let Some(rec) = st.recording.take() else { return };
            if let Some(last) = st.ring.partial() {
                let _ = rec.tx.send(last);
            }
            rec
        };
        drop(rec.tx);
        let _ = rec.writer.join();
    }

    pub fn shutdown(&self) {
        self.finish_recording();
        self.quitting.store(true, Relaxed);
        self.kill();
    }

    fn new_file(&self, kind: &str) -> PathBuf {
        // Kept to the language at the time; the overlay knows all of them.
        let t = unsafe { GetLocalTime() };
        let base = format!(
            "{kind} {:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        );
        (1..)
            .map(|i| if i == 1 { format!("{base}.mp4") } else { format!("{base} ({i}).mp4") })
            .map(|name| self.dir.join(name))
            .find(|p| !p.exists())
            .unwrap()
    }

    fn ffmpeg(&self) -> Command {
        let mut c = Command::new(ffmpeg_path(&self.cfg.misc.ffmpeg));
        c.args(["-hide_banner", "-loglevel", "warning", "-nostats"]);
        c.stderr(crate::log_file().map_or(Stdio::null(), Stdio::from));
        c.creation_flags(CREATE_NO_WINDOW.0);
        c
    }

    /// Writes segments to an MP4 without re-encoding. `live` files survive a crash.
    fn remux(&self, path: &Path, live: bool, segments: impl Iterator<Item = Segment>) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let mut c = self.ffmpeg();
        c.args(["-probesize", "50M", "-analyzeduration", "3M", "-f", "mpegts", "-i", "pipe:0"]);
        c.args(["-map", "0", "-c", "copy"]);
        if self.cfg.video.codec == Codec::Hevc {
            c.args(["-tag:v", "hvc1"]);
        }
        let mixed = self.cfg.audio.mixed_first_track.then_some("Mix");
        let names = mixed.into_iter().chain(self.cfg.audio.tracks.iter().map(|t| t.name.as_str()));
        for (i, name) in names.enumerate() {
            c.arg(format!("-metadata:s:a:{i}")).arg(format!("title={name}"));
            c.arg(format!("-metadata:s:a:{i}")).arg(format!("handler_name={name}"));
        }
        c.args(["-movflags", if live { "+hybrid_fragmented" } else { "+faststart" }]);
        c.arg("-n").arg(path).stdin(Stdio::piped()).stdout(Stdio::null());
        let mut child = c.spawn().map_err(|e| {
            tf!("Could not start FFmpeg: {}", "Não foi possível abrir o FFmpeg: {}", "No se pudo abrir FFmpeg: {}", e)
        })?;
        let mut stdin = child.stdin.take().unwrap();
        let mut written = Ok(());
        for s in segments {
            written = stdin.write_all(&s);
            if written.is_err() {
                break;
            }
        }
        drop(stdin);
        let status = child.wait().map_err(|e| e.to_string())?;
        if !status.success() || written.is_err() {
            return Err(t!(
                "FFmpeg could not write the file (see clip.log). Is the disk full?",
                "O FFmpeg não conseguiu gravar o arquivo (veja clip.log). O disco está cheio?",
                "FFmpeg no pudo escribir el archivo (ver clip.log). ¿El disco está lleno?"
            )
            .into());
        }
        Ok(())
    }

    fn supervise(self: Arc<Self>) {
        let first = Epoch::now();
        let mut failures = 0;
        let mut screen = (0, 0);
        while !self.quitting.load(Relaxed) {
            if !self.wanted() {
                failures = 0;
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            // Video of different sizes can't be joined in one replay.
            let now = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
            if now != screen {
                self.state.lock().unwrap().ring.clear();
                screen = now;
            }
            let started = Instant::now();
            let result = self.capture(first);
            {
                let mut st = self.state.lock().unwrap();
                st.ring.drop_unfinished_frame();
                if let (Some(seg), Some(r)) = (st.ring.close(Instant::now()), &st.recording) {
                    let _ = r.tx.send(seg);
                }
                if !self.replay_on() {
                    st.ring.clear();
                }
            }
            if !self.wanted() {
                continue;
            }
            failures = if started.elapsed() > Duration::from_secs(10) { 0 } else { failures + 1 };
            log(&format!("capture stopped ({result:?}), restarting"));
            let no_ffmpeg = result.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            if no_ffmpeg {
                if failures == 1 {
                    let help = t!(
                        "Clip needs it to record. In a terminal, run: winget install Gyan.FFmpeg\nOr choose ffmpeg.exe in the overlay settings.",
                        "O Clip precisa dele para gravar. Num terminal, rode: winget install Gyan.FFmpeg\nOu escolha o ffmpeg.exe nas configurações do overlay.",
                        "Clip lo necesita para grabar. En una terminal, ejecuta: winget install Gyan.FFmpeg\nO elige ffmpeg.exe en la configuración del overlay."
                    );
                    self.problem(t!("FFmpeg not found", "FFmpeg não encontrado", "FFmpeg no encontrado"), help.into());
                }
            } else if failures == 3 {
                let why = result.err().map_or("clip.log".into(), |e| e.to_string());
                self.problem(
                    t!("Screen capture keeps failing", "A captura de tela continua falhando", "La captura de pantalla sigue fallando"),
                    tf!("{}. Still retrying.", "{}. Tentando de novo.", "{}. Reintentando.", why),
                );
            }
            thread::sleep(Duration::from_millis(if failures < 3 { 300 } else { 5000 }));
        }
    }

    /// One ffmpeg run. `first` keeps timestamps continuous across restarts.
    fn capture(self: &Arc<Self>, first: Epoch) -> std::io::Result<()> {
        let cfg = &self.cfg;
        let epoch = Epoch::now();
        let mut pipes = Vec::new();
        for i in 0..cfg.audio.tracks.len() {
            let id = format!("{}-{i}-{}", std::process::id(), epoch.unix_us);
            pipes.push(Pipe::create(format!(r"\\.\pipe\clip-{id}"))?);
        }

        let mut child = self
            .capture_command(&pipes, epoch, first)
            .spawn()
            .map_err(|e| {
                let text = tf!("Could not start FFmpeg: {}", "Não foi possível abrir o FFmpeg: {}", "No se pudo abrir FFmpeg: {}", e);
                std::io::Error::new(e.kind(), text)
            })?;
        let mut stdout = child.stdout.take().unwrap();
        *self.last_output.lock().unwrap() = Instant::now();
        *self.child.lock().unwrap() = Some(child);
        if !self.wanted() {
            self.kill(); // turned off while we were starting
        }

        let stop = Arc::new(AtomicBool::new(false));
        let paths: Vec<String> = pipes.iter().map(|p| p.path.clone()).collect();
        let mut threads = Vec::new();
        for (track, pipe) in cfg.audio.tracks.iter().cloned().zip(pipes) {
            let (e, stop) = (self.clone(), stop.clone());
            threads.push(thread::spawn(move || audio::run(track, pipe, epoch, stop, || e.kill())));
        }

        let result = self.read_stream(&mut stdout);

        stop.store(true, Relaxed);
        let child = self.child.lock().unwrap().take();
        if let Some(mut c) = child {
            let _ = c.kill();
            let _ = c.wait();
        }
        for p in &paths {
            // Wakes a thread still waiting for ffmpeg to connect.
            let _ = std::fs::File::open(p);
        }
        for t in threads {
            let _ = t.join();
        }
        result
    }

    fn capture_command(&self, pipes: &[Pipe], epoch: Epoch, first: Epoch) -> Command {
        let cfg = &self.cfg;
        let mut c = self.ffmpeg();
        for p in pipes {
            c.args(["-thread_queue_size", "1024", "-probesize", "32", "-analyzeduration", "0"]);
            c.args(["-f", "f32le", "-ar", "48000", "-ch_layout", "stereo", "-i", &p.path]);
        }
        // Number frames on an exact fps grid, starting from the real time of the first one
        // relative to the audio's epoch. Capture times jitter by several ms, so a grid slot
        // is only skipped when capture is clearly behind (more than 1.5 frames).
        let mut graph = format!(
            "ddagrab=output_idx={}:framerate={fps}:draw_mouse={},setpts='\
             st(2,(PTS-STARTPTS)*TB*{fps});\
             st(0,if(eq(N,0),round(((RTCTIME-{})/1000000-{VIDEO_SHIFT})*{fps}),ld(0)));\
             st(1,if(eq(N,0),0,ld(1)+1));\
             st(1,if(gt(ld(2)-ld(1),1.5),round(ld(2)),ld(1)));\
             round((ld(0)+ld(1))/{fps}/TB)'[v]",
            cfg.video.monitor,
            cfg.video.show_cursor as u8,
            epoch.unix_us,
            fps = cfg.video.fps,
        );
        let mix = cfg.audio.mixed_first_track && !pipes.is_empty();
        if mix {
            let inputs: String = (0..pipes.len()).map(|i| format!("[{i}:a]")).collect();
            graph += &format!(";{inputs}amix=inputs={}:normalize=0[mix]", pipes.len());
        }
        c.args(["-filter_complex", &graph, "-map", "[v]"]);
        if mix {
            c.args(["-map", "[mix]"]);
        }
        for i in 0..pipes.len() {
            c.arg("-map").arg(format!("{i}:a"));
        }
        // NVENC through Media Foundation: works on drivers too old for ffmpeg's own nvenc.
        let bsf = match cfg.video.codec {
            Codec::H264 => {
                c.args(["-c:v", "h264_mf", "-profile:v", "100"]); // High profile
                "h264_metadata"
            }
            Codec::Hevc => {
                c.args(["-c:v", "hevc_mf"]);
                "hevc_metadata"
            }
        };
        c.args(["-hw_encoding", "1", "-fps_mode", "passthrough"]);
        c.arg("-b:v").arg(format!("{}M", cfg.video.bitrate_mbps));
        c.arg("-g").arg(cfg.video.fps.to_string());
        c.arg("-bsf:v").arg(format!(
            "{bsf}=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1,\
             setts=ts=TS+{VIDEO_SHIFT}/TB"
        ));
        c.arg("-c:a").arg("aac").arg("-b:a").arg(format!("{}k", cfg.audio.bitrate_kbps));
        let offset = (epoch.unix_us - first.unix_us) as f64 / 1e6;
        c.arg("-output_ts_offset").arg(format!("{offset:.6}"));
        c.args(["-muxdelay", "0", "-muxpreload", "0", "-mpegts_flags", "+pat_pmt_at_frames"]);
        c.args(["-f", "mpegts", "pipe:1"]);
        c.stdin(Stdio::null()).stdout(Stdio::piped());
        c.creation_flags(CREATE_NO_WINDOW.0 | ABOVE_NORMAL_PRIORITY_CLASS.0);
        c
    }

    fn read_stream(&self, stdout: &mut impl Read) -> std::io::Result<()> {
        let mut buf = vec![0u8; PACKET * 1024];
        let mut have = 0;
        loop {
            let n = stdout.read(&mut buf[have..])?;
            if n == 0 {
                return Ok(());
            }
            have += n;
            let now = Instant::now();
            *self.last_output.lock().unwrap() = now;
            let whole = have - have % PACKET;
            let mut st = self.state.lock().unwrap();
            for p in buf[..whole].chunks_exact(PACKET) {
                if p[0] != 0x47 {
                    return Err(std::io::Error::other("corrupt stream from ffmpeg"));
                }
                if let Some(seg) = st.ring.push(p, now)
                    && let Some(r) = &st.recording
                {
                    let _ = r.tx.send(seg);
                }
            }
            drop(st);
            buf.copy_within(whole..have, 0);
            have -= whole;
        }
    }
}
