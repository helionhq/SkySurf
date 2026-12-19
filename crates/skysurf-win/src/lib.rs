//! Skysurf native Windows 10/11 platform layer.
//!
//! * DXGI Desktop Duplication (Optimus-safe adapter matching) with GDI `BitBlt` fallback
//! * `SendInput` mouse/keyboard injection with smooth interpolated agent cursor
//! * Bounded UI Automation walker
//! * Two layered windows (HUD pill + click-through full-screen overlay) excluded from capture
//! * System tray, global hotkeys, double-Esc emergency stop, native settings window
//! * WASAPI microphone capture via `cpal`
//!
//! On non-Windows targets a headless stub (backed by `skysurf_core::MockPlatformBackend`)
//! supports the common application interface so the rest of the workspace builds and tests on Linux.
//! The `mock()` and `emit_shell_event()` helpers are headless-only test hooks.

pub mod audio;
pub mod capture;
mod events;
pub mod input;

pub use audio::resample_mono_f32_to_pcm16;
pub use capture::encode_bgra_to_frame;
pub use events::{QuickSettingsBaseline, QuickSettingsPatch, ShellEvent, TextKeyEvent};
pub use input::parse_key_chord;

#[cfg(windows)]
mod backend;
#[cfg(windows)]
mod os_actions;
#[cfg(windows)]
mod overlay;
#[cfg(windows)]
mod settings_dlg;
#[cfg(windows)]
mod shell;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod uia;
#[cfg(windows)]
mod util;

#[cfg(windows)]
pub use audio::MicCaptureGuard;
#[cfg(windows)]
pub use backend::WinPlatformBackend;

#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::{MicCaptureGuard, WinPlatformBackend};
