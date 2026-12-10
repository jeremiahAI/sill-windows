//! Handwritten pieces omitted by bindgen (FFmpeg 8.1 headers).
pub mod sys;
use std::ffi::c_void;
/// errno.h EAGAIN in the MSVC CRT; AVERROR(e) is -(e).
pub const fn av_error(errno: i32) -> i32 {
    -errno
}
pub const EAGAIN: i32 = 11;
pub const AVERROR_EOF: i32 = -(u32::from_le_bytes(*b"EOF ") as i32);
#[repr(C)]
#[allow(non_snake_case)]
pub struct AVD3D11VADeviceContext {
    pub device: *mut c_void,
    pub device_context: *mut c_void,
    pub video_device: *mut c_void,
    pub video_context: *mut c_void,
    pub lock: Option<unsafe extern "C" fn(*mut c_void)>,
    pub unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    pub lock_ctx: *mut c_void,
    pub BindFlags: u32,
    pub MiscFlags: u32,
}
pub fn check(code: i32) -> anyhow::Result<()> {
    if code >= 0 {
        return Ok(());
    }
    let mut msg = [0i8; 128];
    unsafe {
        sys::av_strerror(code, msg.as_mut_ptr(), msg.len() as _);
    }
    anyhow::bail!(
        "FFmpeg {code}: {}",
        unsafe { std::ffi::CStr::from_ptr(msg.as_ptr()) }.to_string_lossy()
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handwritten_abi() {
        assert_eq!(std::mem::size_of::<AVD3D11VADeviceContext>(), 64);
        assert_eq!(av_error(EAGAIN), -11);
        assert_eq!(AVERROR_EOF, -541478725);
    }
}
