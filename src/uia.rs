//! Construct only after CoInitializeEx on the owning native thread.
use windows::{
    Win32::{System::Com::*, UI::Accessibility::*},
    core::Interface,
};
pub fn automation() -> Option<IUIAutomation> {
    unsafe {
        let uia: IUIAutomation = match CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
        {
            Ok(uia) => uia,
            Err(e) => {
                tracing::warn!("CUIAutomation8 unavailable: {e}");
                return None;
            }
        };
        match uia.cast::<IUIAutomation2>() {
            Ok(v) => {
                if v.SetConnectionTimeout(150).is_err() || v.SetTransactionTimeout(150).is_err() {
                    tracing::warn!("UI Automation timeout configuration failed");
                    return None;
                }
            }
            Err(e) => {
                tracing::warn!("UI Automation 2 unavailable: {e}");
                return None;
            }
        }
        Some(uia)
    }
}
