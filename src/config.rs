use serde::Deserialize;
use std::path::{Path, PathBuf};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TomlError, Value, value};

pub const DEFAULT: &str = include_str!("default_config.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub output_dir: String,
    pub replay_seconds: u64,
    pub max_buffer_mb: usize,
    pub hotkeys: Hotkeys,
    pub video: Video,
    pub audio: Audio,
    pub misc: Misc,
}

#[derive(Deserialize, Clone, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Hotkeys {
    pub save_replay: String,
    pub toggle_recording: String,
    #[serde(default = "default_overlay_key")] // missing in older settings files
    pub overlay: String,
}

fn default_overlay_key() -> String {
    "Ctrl+Alt+Z".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Video {
    pub monitor: u32,
    pub fps: u32,
    pub codec: Codec,
    pub bitrate_mbps: u32,
    pub show_cursor: bool,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audio {
    pub bitrate_kbps: u32,
    pub mixed_first_track: bool,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

#[derive(Deserialize, Clone, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Track {
    pub name: String,
    pub source: Source,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(try_from = "String")]
pub enum Source {
    System,
    Mic(Option<String>),
    App(String),
    Except(String),
}

impl TryFrom<String> for Source {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        let (kind, arg) = match s.split_once(':') {
            Some((k, a)) => (k.trim(), Some(a.trim().to_string())),
            None => (s.trim(), None),
        };
        match (kind, arg) {
            ("system", None) => Ok(Source::System),
            ("mic", None) => Ok(Source::Mic(None)),
            ("mic", Some(name)) if !name.is_empty() => Ok(Source::Mic(Some(name))),
            ("app", Some(exe)) if !exe.is_empty() => Ok(Source::App(exe)),
            ("except", Some(exe)) if !exe.is_empty() => Ok(Source::Except(exe)),
            _ => Err(format!("unknown audio source \"{s}\"")),
        }
    }
}

impl Source {
    /// as shown in the overlay and used for track names
    pub fn label(&self) -> String {
        let stem = |exe: &str| exe.trim_end_matches(".exe").to_string();
        match self {
            Source::System => "Desktop".into(),
            Source::Mic(None) => "Microphone".into(),
            Source::Mic(Some(name)) => name.clone(),
            Source::App(exe) => stem(exe),
            Source::Except(exe) => format!("Desktop without {}", stem(exe)),
        }
    }

    /// as written in the settings file
    fn key(&self) -> String {
        match self {
            Source::System => "system".into(),
            Source::Mic(None) => "mic".into(),
            Source::Mic(Some(name)) => format!("mic:{name}"),
            Source::App(exe) => format!("app:{exe}"),
            Source::Except(exe) => format!("except:{exe}"),
        }
    }
}

/// the part of the config that the overlay edits
#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub ffmpeg: String,
    pub codec: Codec,
    pub output_dir: String,
    pub replay_seconds: u64,
    pub bitrate_mbps: u32,
    pub tracks: Vec<Option<Track>>, // none = empty slot
    pub hotkeys: Hotkeys,
}

impl Settings {
    /// updates the text of a settings file, keeping comments and everything else.
    pub fn write_into(&self, text: &str) -> Result<String, String> {
        fn set(table: &mut Item, key: &str, v: impl Into<Value>) {
            let mut v = v.into();
            if let Some(old) = table.get(key).and_then(Item::as_value) {
                let same_text = old.as_str().is_some() && old.as_str() == v.as_str();
                let same_number = old.as_integer().is_some() && old.as_integer() == v.as_integer();
                if same_text || same_number {
                    return; // keeps the way it was written
                }
                *v.decor_mut() = old.decor().clone(); // keeps the comment after the value
            }
            table[key] = Item::Value(v);
        }
        let mut doc: DocumentMut = text.parse().map_err(|e: TomlError| e.to_string())?;
        let root = doc.as_item_mut();
        set(root, "output_dir", &self.output_dir);
        set(root, "replay_seconds", self.replay_seconds as i64);
        set(&mut root["misc"], "ffmpeg", &self.ffmpeg);
        set(&mut root["video"], "codec", if self.codec == Codec::H264 { "h264" } else { "hevc" });
        set(&mut root["video"], "bitrate_mbps", self.bitrate_mbps as i64);

        let keys = &mut root["hotkeys"];
        set(keys, "save_replay", &self.hotkeys.save_replay);
        set(keys, "toggle_recording", &self.hotkeys.toggle_recording);
        set(keys, "overlay", &self.hotkeys.overlay);

        let audio = &mut root["audio"];
        if audio.get("tracks").is_none_or(|t| !t.is_array_of_tables()) {
            audio["tracks"] = Item::ArrayOfTables(ArrayOfTables::new());
        }
        let list = audio["tracks"].as_array_of_tables_mut().ok_or("audio.tracks is not a list")?;
        let tracks: Vec<&Track> = self.tracks.iter().flatten().collect();
        while list.len() > tracks.len() {
            list.remove(list.len() - 1);
        }
        while list.len() < tracks.len() {
            list.push(Table::new());
        }
        for (table, t) in list.iter_mut().zip(tracks) {
            let is = |key, v: &str| table.get(key).and_then(Item::as_str) == Some(v);
            let (same_name, same_source) = (is("name", &t.name), is("source", &t.source.key()));
            if !same_name {
                table["name"] = value(&t.name);
            }
            if !same_source {
                table["source"] = value(t.source.key());
            }
        }
        let text = doc.to_string();
        Config::parse(&text)?; // never write something that can't be loaded
        Ok(text)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Misc {
    pub ffmpeg: String,
    pub sounds: bool,
    #[serde(default = "yes")] // missing in older settings files
    pub notifications: bool,
}

fn yes() -> bool {
    true
}

/// the program to run for the `ffmpeg` setting. A fresh winget install isn't in the PATH
/// of programs that were already open, so look there too
pub fn ffmpeg_path(setting: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    if setting == "ffmpeg" && !std::env::split_paths(&path).any(|d| d.join("ffmpeg.exe").is_file()) {
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default());
        let winget = local.join(r"Microsoft\WinGet\Links\ffmpeg.exe");
        if winget.is_file() {
            return winget;
        }
    }
    setting.into()
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        let c: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        if c.video.fps == 0 || c.video.bitrate_mbps == 0 || c.replay_seconds == 0 {
            return Err("fps, bitrate_mbps and replay_seconds must be above 0".into());
        }
        Ok(c)
    }

    /// loads the settings file, creating it with defaults on first run
    pub fn load(path: &Path) -> Result<Config, String> {
        if !path.exists() {
            std::fs::write(path, DEFAULT).map_err(|e| e.to_string())?;
        }
        Self::parse(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
    }

    pub fn settings(&self) -> Settings {
        Settings {
            ffmpeg: self.misc.ffmpeg.clone(),
            codec: self.video.codec,
            output_dir: self.output_dir.clone(),
            replay_seconds: self.replay_seconds,
            bitrate_mbps: self.video.bitrate_mbps,
            tracks: self.audio.tracks.iter().cloned().map(Some).collect(),
            hotkeys: self.hotkeys.clone(),
        }
    }

    pub fn output_dir(&self, videos: PathBuf) -> PathBuf {
        if self.output_dir.is_empty() { videos.join("Clip") } else { PathBuf::from(&self.output_dir) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let c = Config::parse(DEFAULT).unwrap();
        assert_eq!(c.audio.tracks.len(), 2);
        assert_eq!(c.audio.tracks[0].source, Source::System);
    }

    fn track(source: Source) -> Option<Track> {
        Some(Track { name: source.label(), source })
    }

    #[test]
    fn unchanged_settings_leave_the_file_alone() {
        let c = Config::parse(DEFAULT).unwrap();
        assert_eq!(c.settings().write_into(DEFAULT).unwrap(), DEFAULT);
    }

    #[test]
    fn edits_round_trip_and_keep_comments() {
        let s = Settings {
            ffmpeg: r"C:\a b\ffmpeg.exe".into(),
            codec: Codec::Hevc,
            output_dir: r"D:\Clips".into(),
            replay_seconds: 45,
            bitrate_mbps: 80,
            tracks: vec![
                track(Source::Except("Discord.exe".into())),
                None,
                track(Source::App("Discord.exe".into())),
                track(Source::Mic(Some("Mic (USB: 2)".into()))),
            ],
            hotkeys: Hotkeys {
                save_replay: "F8".into(),
                toggle_recording: "Alt+Insert".into(),
                overlay: "Ctrl+Shift+O".into(),
            },
        };
        let text = s.write_into(DEFAULT).unwrap();
        let mut want = s.clone();
        want.tracks.retain(Option::is_some);
        assert_eq!(Config::parse(&text).unwrap().settings(), want);
        let comments = |t: &str| t.matches('#').count();
        assert_eq!(comments(&text), comments(DEFAULT));

        // Down to no audio at all, and back.
        let none = Settings { tracks: vec![None; 3], ..s.clone() }.write_into(&text).unwrap();
        assert!(Config::parse(&none).unwrap().audio.tracks.is_empty());
        let again = s.write_into(&none).unwrap();
        assert_eq!(Config::parse(&again).unwrap().settings(), want);
    }

    #[test]
    fn older_settings_files_still_load() {
        let newer = |l: &&str| !l.starts_with("overlay =") && !l.starts_with("notifications =");
        let old: Vec<&str> = DEFAULT.lines().filter(newer).collect();
        assert_eq!(old.len(), DEFAULT.lines().count() - 2);
        let c = Config::parse(&old.join("\n")).unwrap();
        assert_eq!(c.hotkeys.overlay, "Ctrl+Alt+Z");
        assert!(c.misc.notifications);
    }

    #[test]
    fn sources() {
        let p = |s: &str| Source::try_from(s.to_string());
        assert_eq!(p("app:Discord.exe"), Ok(Source::App("Discord.exe".into())));
        assert_eq!(p("except: a.exe"), Ok(Source::Except("a.exe".into())));
        assert_eq!(p("mic"), Ok(Source::Mic(None)));
        assert!(p("app:").is_err());
        assert!(p("speakers").is_err());
    }
}
