#[cfg(windows)]
pub mod decode;
pub mod discovery;
#[cfg(windows)]
pub mod ffmpeg;
pub mod hosts;
pub mod identity;
pub mod input;
pub mod keymap;
pub mod pair;
pub mod session;
pub mod video;

#[cfg(windows)]
pub mod gui;
pub mod interaction;

pub mod address;
pub mod instance;

pub mod runtime;

pub mod options;

pub mod design;
