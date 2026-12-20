//! captures one audio source and writes it to a pipe as gap-free 48 kHz stereo f32,
//! where sample N always belongs to time `epoch + N / 48000`
use crate::config::{Source, Track};
use crate::log;
use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};
use wasapi::*;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_OUTBOUND};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Pipes::*;
use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows::core::HSTRING;

const FRAME: usize = 8; // 2 channels * f32
const RATE: i64 = 48_000;
/// silence is only filled in this far behind real time, so late packets still fit.
const LAG: i64 = RATE / 5;
const HARD_RESYNC: i64 = RATE / 20;
const SOFT_RESYNC: i64 = RATE / 200;
/// falling this far behind means the PC slept.
const SLEPT: i64 = RATE * 10;

/// a moment in time on both clocks we need: QPC (audio packets) and Unix time (ffmpeg)
#[derive(Clone, Copy)]
pub struct Epoch {
    qpc: i64, // 100 ns units
    pub unix_us: i64,
}

fn qpc_100ns() -> i64 {
    let (mut count, mut freq) = (0, 0);
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (count as i128 * 10_000_000 / freq as i128) as i64
}

impl Epoch {
    pub fn now() -> Self {
        let ft = unsafe { GetSystemTimePreciseAsFileTime() };
        let since_1601 = ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64;
        Epoch { qpc: qpc_100ns(), unix_us: since_1601 / 10 - 11_644_473_600_000_000 }
    }
    fn frames_at(&self, qpc: i64) -> i64 {
        (qpc - self.qpc) * RATE / 10_000_000
    }
    fn frames_now(&self) -> i64 {
        self.frames_at(qpc_100ns())
    }
}

pub struct Pipe {
    handle: HANDLE,
    pub path: String,
}
unsafe impl Send for Pipe {}

impl Pipe {
    pub fn create(path: String) -> std::io::Result<Pipe> {
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(&path),
                PIPE_ACCESS_OUTBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4 << 20, // about 10 s, so a busy ffmpeg never stalls capture
                0,
                0,
                None,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Pipe { handle, path })
    }

    /// waits for ffmpeg to open the other end
    fn connect(self) -> File {
        unsafe {
            let _ = ConnectNamedPipe(self.handle, None);
            File::from_raw_handle(self.handle.0)
        }
    }
}

/// what to open right now for a source. changes when devices or programs come and go
#[derive(Clone, PartialEq, Debug)]
enum Target {
    Device(String),
    Process { pid: u32, include: bool },
}

fn resolve(source: &Source) -> Option<Target> {
    let en = DeviceEnumerator::new().ok()?;
    let default = |dir| en.get_default_device(dir).ok()?.get_id().ok().map(Target::Device);
    match source {
        Source::System => default(Direction::Render),
        Source::Mic(None) => default(Direction::Capture),
        Source::Mic(Some(name)) => {
            let name = name.to_lowercase();
            let devices = en.get_device_collection(Direction::Capture).ok()?;
            let dev = devices
                .into_iter()
                .flatten()
                .find(|d| d.get_friendlyname().is_ok_and(|n| n.to_lowercase().contains(&name)))?;
            dev.get_id().ok().map(Target::Device)
        }
        Source::App(exe) => Some(Target::Process { pid: find_process(exe)?, include: true }),
        Source::Except(exe) => match find_process(exe) {
            Some(pid) => Some(Target::Process { pid, include: false }),
            None => default(Direction::Render),
        },
    }
}

struct Process {
    pid: u32,
    parent: u32,
    exe: String,
}

fn processes() -> Vec<Process> {
    let mut all = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return all };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            let exe = String::from_utf16_lossy(&e.szExeFile[..len]);
            all.push(Process { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe });
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    all
}

/// finds a program's topmost process; its children are captured along with it
fn find_process(exe: &str) -> Option<u32> {
    let mut found = processes();
    found.retain(|p| p.exe.eq_ignore_ascii_case(exe));
    let root = found.iter().find(|p| !found.iter().any(|q| q.pid == p.parent));
    root.or(found.first()).map(|p| p.pid)
}

/// names of microphones, and of programs that currently have sound open
pub fn list_sources() -> (Vec<String>, Vec<String>) {
    let Ok(en) = DeviceEnumerator::new() else { return Default::default() };
    let mics = en.get_device_collection(Direction::Capture).map(|devices| {
        devices.into_iter().flatten().filter_map(|d| d.get_friendlyname().ok()).collect()
    });
    let sessions = || -> Result<Vec<u32>, WasapiError> {
        let sessions = en
            .get_default_device(Direction::Render)?
            .get_iaudiosessionmanager()?
            .get_audiosessionenumerator()?;
        let count = sessions.get_count()?;
        Ok((0..count).filter_map(|i| sessions.get_session(i).ok()?.get_process_id().ok()).collect())
    };
    let pids = sessions().unwrap_or_default();
    let mut apps: Vec<String> = processes()
        .into_iter()
        .filter(|p| p.pid != 0 && pids.contains(&p.pid) && !p.exe.eq_ignore_ascii_case("clip.exe"))
        .map(|p| p.exe)
        .collect();
    apps.sort_by_key(|a| a.to_lowercase());
    apps.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    (mics.unwrap_or_default(), apps)
}

struct Capture {
    target: Target,
    client: AudioClient,
    reader: AudioCaptureClient,
}

impl Capture {
    fn open(target: Target) -> Result<Capture, WasapiError> {
        let mut client = match &target {
            Target::Device(id) => DeviceEnumerator::new()?.get_device(id)?.get_iaudioclient()?,
            Target::Process { pid, include } => {
                AudioClient::new_application_loopback_client(*pid, *include)?
            }
        };
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None);
        let mode = StreamMode::PollingShared { autoconvert: true, buffer_duration_hns: 5_000_000 };
        client.initialize_client(&format, Direction::Capture, mode, None)?;
        let reader = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Capture { target, client, reader })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

/// places timestamped packets on a continuous timeline
#[derive(Default)]
struct Timeline {
    written: i64,
    out: Vec<u8>,
}

impl Timeline {
    fn silence_until(&mut self, frame: i64) {
        if frame > self.written {
            self.out.resize(self.out.len() + (frame - self.written) as usize * FRAME, 0);
            self.written = frame;
        }
    }

    fn place(&mut self, mut data: &[u8], start: i64) {
        let ahead = self.written - start;
        if ahead < -HARD_RESYNC {
            self.silence_until(start);
        } else if ahead > HARD_RESYNC {
            data = &data[(ahead as usize * FRAME).min(data.len())..];
        } else if ahead > SOFT_RESYNC && data.len() >= FRAME {
            data = &data[FRAME..]; // clock drift: drop one sample, inaudible
        } else if ahead < -SOFT_RESYNC && data.len() >= FRAME {
            self.out.extend_from_slice(&data[..FRAME]); // or repeat one
            self.written += 1;
        }
        self.out.extend_from_slice(data);
        self.written += (data.len() / FRAME) as i64;
    }
}

/// Runs until `stop` is set or ffmpeg closes the pipe. Calls `abort` if the PC slept
pub fn run(track: Track, pipe: Pipe, epoch: Epoch, stop: Arc<AtomicBool>, abort: impl Fn()) {
    let mut file = pipe.connect();
    let _ = initialize_mta().ok();

    let mut tl = Timeline::default();
    let mut capture: Option<Capture> = None;
    let mut next_check = Instant::now();
    let mut last_error = String::new();
    let mut buf = Vec::new();

    while !stop.load(Relaxed) {
        if Instant::now() >= next_check {
            next_check = Instant::now() + Duration::from_secs(2);
            let target = resolve(&track.source);
            if capture.as_ref().map(|c| &c.target) != target.as_ref() {
                capture = None;
                match target.map(Capture::open) {
                    Some(Ok(c)) => {
                        log(&format!("audio \"{}\": capturing {:?}", track.name, c.target));
                        last_error.clear();
                        capture = Some(c);
                    }
                    Some(Err(e)) if e.to_string() != last_error => {
                        last_error = e.to_string();
                        log(&format!("audio \"{}\": {last_error}", track.name));
                    }
                    _ => {}
                }
            }
        }

        if epoch.frames_now() - tl.written > SLEPT {
            log("fell too far behind (PC slept?), restarting capture");
            abort();
            return;
        }
        if let Some(c) = &capture
            && let Err(e) = drain(c, &epoch, &mut tl, &mut buf)
        {
            log(&format!("audio \"{}\": lost device: {e}", track.name));
            capture = None;
            next_check = Instant::now() + Duration::from_millis(300);
        }
        tl.silence_until(epoch.frames_now() - LAG);
        if file.write_all(&tl.out).is_err() {
            return; // ffmpeg is gone
        }
        tl.out.clear();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn drain(c: &Capture, epoch: &Epoch, tl: &mut Timeline, buf: &mut Vec<u8>) -> Result<(), WasapiError> {
    loop {
        let frames = c.reader.get_next_packet_size()?.unwrap_or(0) as usize;
        if frames == 0 {
            return Ok(());
        }
        buf.resize(frames * FRAME, 0);
        let (got, info) = c.reader.read_from_device(buf)?;
        let start = if info.timestamp == 0 || info.flags.timestamp_error {
            epoch.frames_now() - got as i64
        } else {
            epoch.frames_at(info.timestamp as i64)
        };
        tl.place(&buf[..got as usize * FRAME], start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_fills_gaps_and_drops_overlap() {
        let pkt = vec![1u8; 480 * FRAME];
        let mut t = Timeline::default();
        t.place(&pkt, 0);
        t.place(&pkt, 480);
        assert_eq!(t.written, 960);
        t.place(&pkt, 48_000); // after a silent second
        assert_eq!(t.written, 48_480);
        assert!(t.out[960 * FRAME..48_000 * FRAME].iter().all(|b| *b == 0));
        t.place(&pkt, 0); // far too late: dropped
        assert_eq!(t.written, 48_480);
        assert_eq!(t.out.len() as i64, t.written * FRAME as i64);
    }

    #[test]
    fn timeline_follows_clock_drift() {
        let pkt = vec![1u8; 480 * FRAME];
        for drift in [-0.1, 0.1] {
            let mut t = Timeline::default();
            for i in 0..20_000 {
                let start = (i as f64 * (480.0 + drift)) as i64;
                t.place(&pkt, start);
                assert!((t.written - 480 - start).abs() <= SOFT_RESYNC + 2);
            }
        }
    }
}
