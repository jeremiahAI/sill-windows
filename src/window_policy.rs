/// App-window eligibility shared by the catalog and the sizer. Values are Win32 style bits.
pub fn is_app_window(
    style: u32,
    ex: u32,
    owned: bool,
    class: &str,
    title: &str,
    width: i32,
    height: i32,
) -> bool {
    const CHILD: u32 = 0x40000000;
    const TOOL: u32 = 0x80;
    const APP: u32 = 0x40000;
    const NO_ACTIVATE: u32 = 0x08000000;
    style & CHILD == 0
        && ex & (TOOL | NO_ACTIVATE) == 0
        && (!owned || ex & APP != 0)
        && (!title.trim().is_empty() || ex & APP != 0)
        && width >= 120
        && height >= 60
        && !matches!(
            class.to_ascii_lowercase().as_str(),
            "xaml_windowedpopupclass"
                | "microsoft.ui.content.popupwindowsitebridge"
                | "tooltips_class32"
                | "#32768"
                | "sysshadow"
                | "combolbox"
                | "systooltip"
                | "xamlexplorerhostislandwindow"
                | "progman"
                | "shell_traywnd"
                | "shell_secondarytraywnd"
                | "workerw"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_transient_windows_even_with_app_override() {
        for class in [
            "tooltips_class32",
            "TOOLTIPS_CLASS32",
            "Xaml_WindowedPopupClass",
            "Microsoft.UI.Content.PopupWindowSiteBridge",
            "#32768",
            "ComboLBox",
            "SysShadow",
            "Progman",
        ] {
            assert!(!is_app_window(
                0, 0x40000, false, class, "Untitled", 143, 82
            ));
        }
        for (style, ex) in [(0x40000000, 0), (0, 0x80), (0, 0x08000000)] {
            assert!(!is_app_window(
                style,
                ex | 0x40000,
                false,
                "App",
                "Title",
                800,
                600
            ));
        }
    }
    #[test]
    fn app_override_owner_title_and_minimum_size() {
        assert!(is_app_window(0, 0, false, "Notepad", "Title", 120, 60));
        assert!(!is_app_window(0, 0, true, "App", "Title", 800, 600));
        assert!(!is_app_window(0, 0, false, "App", "  ", 800, 600));
        assert!(is_app_window(0, 0x40000, true, "App", "", 800, 600));
        for (w, h) in [(119, 60), (120, 59), (0, 0), (-1, 100)] {
            assert!(!is_app_window(0, 0, false, "App", "Title", w, h));
        }
    }
}
