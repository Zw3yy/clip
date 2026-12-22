# Clip

$\color{red}{\text{WARNING: NOT TESTED ON AMD HARDWARE!}}$

Instant replay and screen recorder that lives in the tray. Each audio source gets its own track.

Build: `cargo build --release`, then run `target\release\clip.exe`. Needs FFmpeg
(`winget install Gyan.FFmpeg`).

- Ctrl+Alt+F10 saves the replay, Ctrl+Alt+F9 starts/stops a recording
- Ctrl+Alt+Z (or a click on the tray icon) opens the overlay: replay buffer on/off, recent clips, clips folder.
  Its gear opens all settings (also tray icon > Settings): language, sounds, messages, video, audio tracks, hotkeys
- A message in the upper left corner confirms saves and recordings (can be turned off in Settings)
- Files go to `Videos\Clip`
- English, Brazilian Portuguese and Spanish; Automatic follows Windows. `CLIP_LANG=en|pt|es` overrides it for testing
- Which monitor to record: tray icon > Edit settings file, then Restart (`%APPDATA%\Clip\config.toml`)
- Log: `%APPDATA%\Clip\clip.log`
- `clip.exe save | record | replay | overlay | quit` controls the running instance

## How it works

`engine.rs` runs FFmpeg (desktop capture > NVENC via Media Foundation > MPEG-TS on stdout).
`audio.rs` captures each source with WASAPI and feeds it to FFmpeg through a named pipe.
`ring.rs` keeps the stream in RAM, cut at keyframes. Saving copies it into an MP4 without
re-encoding. `main.rs` is the tray icon and hotkeys. `toast.rs` draws the corner
message. `hotkey.rs` reads key combinations. `overlay.rs` is the panel: a separate
short-lived process that edits the settings file and tells the recorder to restart, or only to
reload when just the language, sounds or messages changed. `lang.rs` holds the `t!` macros: every
text is written where it's used, in English, Portuguese and Spanish.