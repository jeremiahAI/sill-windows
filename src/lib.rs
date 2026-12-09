pub mod annexb;
pub mod audio;
#[cfg(windows)]
pub mod audio_capture;
pub mod audio_encoder;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod catalog;
#[cfg(windows)]
pub mod encoder;
pub mod identity;
#[cfg(windows)]
pub mod input;
pub mod input_policy;
pub mod media_clock;
pub mod pairing;
pub mod payloads;
pub mod session;
#[cfg(windows)]
pub mod sizer;
pub mod stage2;
pub mod tls;
pub mod video_policy;
pub mod window_policy;
pub mod wire;

pub fn host_addresses() -> Vec<String> {
    let lines = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| !a.is_loopback())
        .map(|a| a.ip().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    crate::stage2::usable_addresses(&lines)
}

#[cfg(windows)]
pub mod apps;
#[cfg(windows)]
pub mod clipboard_windows;
#[cfg(windows)]
pub mod cursor;
#[cfg(windows)]
pub mod displays;
#[cfg(windows)]
pub mod features;
#[cfg(windows)]
pub mod menus;
#[cfg(windows)]
pub mod platform_window;
#[cfg(windows)]
pub mod pointer;
#[cfg(windows)]
pub mod text_focus;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod uia;

#[cfg(windows)]
pub mod discovery;

#[cfg(windows)]
pub mod uia_menus;

pub mod install;
pub mod service;
pub mod vdd;

#[cfg(windows)]
pub mod virtual_stage;

pub mod lock_policy;
#[cfg(windows)]
pub mod secure;
pub mod secure_policy;
pub mod secure_protocol;
#[cfg(windows)]
pub mod session_lock;

#[cfg(windows)]
pub mod secure_capture;
