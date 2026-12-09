use crate::stage2::AppInfo;
use anyhow::{Result, ensure};
use std::io::Cursor;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::Com::*,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{Interface, PCWSTR},
};
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
unsafe fn display_name(item: &IShellItem, kind: SIGDN) -> Result<String> {
    unsafe {
        let p = item.GetDisplayName(kind)?;
        let s = p.to_string();
        CoTaskMemFree(Some(p.0.cast()));
        Ok(s?)
    }
}
pub fn list() -> Result<Vec<AppInfo>> {
    unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let en: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut apps = vec![];
        loop {
            let mut item = [None];
            let mut fetched = 0;
            if en.Next(&mut item, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            if let Some(item) = item[0].take() {
                // AppsFolder's parent-relative parsing name is its AUMID (including desktop registrations).
                if let (Ok(name), Ok(bundle_id)) = (
                    display_name(&item, SIGDN_NORMALDISPLAY),
                    display_name(&item, SIGDN_PARENTRELATIVEPARSING),
                ) && !bundle_id.is_empty()
                    && bundle_id.len() <= 32767
                {
                    apps.push(AppInfo { name, bundle_id });
                }
            }
            if apps.len() >= 4096 {
                break;
            }
        }
        apps.sort_by_key(|a| a.name.to_lowercase());
        crate::stage2::dedup_apps(&mut apps);
        Ok(apps)
    }
}
pub fn launch(id: &str) -> Result<u32> {
    let mut pid = 0;
    unsafe {
        let id_w = wide(id);
        if id.contains('!') {
            let manager: IApplicationActivationManager =
                CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)?;
            pid = manager.ActivateApplication(
                PCWSTR(id_w.as_ptr()),
                windows::core::w!(""),
                AO_NONE,
            )?;
        } else if std::path::Path::new(id).is_absolute() {
            ensure!(
                ShellExecuteW(
                    None,
                    windows::core::w!("open"),
                    PCWSTR(id_w.as_ptr()),
                    None,
                    None,
                    SW_SHOWNORMAL
                )
                .0 as isize
                    > 32,
                "ShellExecute launch failed"
            );
        } else {
            let path = wide(&format!("shell:AppsFolder\\{id}"));
            ensure!(
                ShellExecuteW(
                    None,
                    windows::core::w!("open"),
                    PCWSTR(path.as_ptr()),
                    None,
                    None,
                    SW_SHOWNORMAL
                )
                .0 as isize
                    > 32,
                "AppsFolder launch failed"
            );
        }
    }
    tracing::info!(bundle_id = id, "app launched");
    Ok(pid)
}
pub fn icon(id: &str) -> Result<Vec<u8>> {
    unsafe {
        let path = wide(&format!("shell:AppsFolder\\{id}"));
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
        let factory: IShellItemImageFactory = item.cast()?;
        let bitmap = factory.GetImage(
            SIZE { cx: 64, cy: 64 },
            SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT,
        )?;
        let result = bitmap_png(bitmap);
        let _ = DeleteObject(bitmap.into());
        result
    }
}
pub fn bitmap_png(bitmap: HBITMAP) -> Result<Vec<u8>> {
    unsafe {
        let mut bm = BITMAP::default();
        ensure!(
            GetObjectW(
                bitmap.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _)
            ) != 0,
            "GetObject bitmap"
        );
        ensure!(
            bm.bmWidth > 0 && bm.bmWidth <= 4096 && bm.bmHeight > 0 && bm.bmHeight <= 4096,
            "bitmap dimensions"
        );
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bm.bmWidth,
                biHeight: -bm.bmHeight,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (bm.bmWidth * bm.bmHeight * 4) as usize];
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.0.is_null(), "icon DC");
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            bm.bmHeight as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);
        ensure!(lines == bm.bmHeight, "GetDIBits");
        let alpha = pixels.chunks_exact(4).any(|p| p[3] != 0);
        for p in pixels.chunks_exact_mut(4) {
            p.swap(0, 2);
            if !alpha {
                p[3] = 255;
            } else if p[3] > 0 {
                for i in 0..3 {
                    p[i] = (u32::from(p[i]) * 255 / u32::from(p[3])).min(255) as u8;
                }
            }
        }
        let image =
            image::RgbaImage::from_raw(bm.bmWidth as u32, bm.bmHeight as u32, pixels).unwrap();
        let mut out = Cursor::new(vec![]);
        image::DynamicImage::ImageRgba8(image)
            .thumbnail(64, 64)
            .write_to(&mut out, image::ImageFormat::Png)?;
        Ok(out.into_inner())
    }
}
