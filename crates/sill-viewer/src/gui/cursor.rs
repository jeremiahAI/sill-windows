use anyhow::{Context, Result, ensure};
use sill_core::payloads::CursorShape;
use std::io::Cursor as Reader;
use windows::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};

pub struct Cursor {
    handle: HCURSOR,
}
impl Cursor {
    #[cfg(test)]
    pub fn new(shape: &CursorShape, scale: [f64; 2]) -> Result<Self> {
        let rgba = Self::decode(shape)?;
        Self::from_rgba(shape, &rgba, scale)
    }
    pub fn decode(shape: &CursorShape) -> Result<image::RgbaImage> {
        // Bound decompression as well as the already validated compressed payload.
        let mut reader =
            image::ImageReader::with_format(Reader::new(&shape.png), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(1024);
        limits.max_image_height = Some(1024);
        limits.max_alloc = Some(8 << 20);
        reader.limits(limits);
        Ok(reader.decode()?.into_rgba8())
    }
    pub fn from_rgba(
        shape: &CursorShape,
        rgba: &image::RgbaImage,
        scale: [f64; 2],
    ) -> Result<Self> {
        let w = (shape.width as f64 * scale[0]).round().clamp(1., 512.) as u32;
        let h = (shape.height as f64 * scale[1]).round().clamp(1., 512.) as u32;
        let resized = image::imageops::resize(rgba, w, h, image::imageops::FilterType::Triangle);
        let mut bytes = resized.into_raw();
        // A color cursor uses a premultiplied BGRA DIB, with a zero AND mask.
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            for i in 0..3 {
                pixel[i] = (pixel[i] as u16 * pixel[3] as u16 / 255) as u8;
            }
        }
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            if bits.is_null() {
                let _ = DeleteObject(color.into());
                anyhow::bail!("cursor bitmap has no storage");
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), bits.cast(), bytes.len());
            let mask_bytes = vec![0u8; (w as usize).div_ceil(16) * 2 * h as usize];
            let mask = CreateBitmap(w as i32, h as i32, 1, 1, Some(mask_bytes.as_ptr().cast()));
            if mask.is_invalid() {
                let _ = DeleteObject(color.into());
                anyhow::bail!("cursor mask allocation failed");
            }
            let result = CreateIconIndirect(&ICONINFO {
                fIcon: false.into(),
                xHotspot: (shape.hot_x as f64 * scale[0])
                    .round()
                    .clamp(0., (w - 1) as f64) as u32,
                yHotspot: (shape.hot_y as f64 * scale[1])
                    .round()
                    .clamp(0., (h - 1) as f64) as u32,
                hbmMask: mask,
                hbmColor: color,
            });
            let _ = DeleteObject(color.into());
            let _ = DeleteObject(mask.into());
            let handle = HCURSOR(result.context("create host cursor")?.0);
            ensure!(!handle.is_invalid(), "invalid cursor");
            Ok(Self { handle })
        }
    }
    pub fn handle(&self) -> HCURSOR {
        self.handle
    }
}
impl Drop for Cursor {
    fn drop(&mut self) {
        unsafe {
            if GetCursor() == self.handle
                && let Ok(arrow) = LoadCursorW(None, IDC_ARROW)
            {
                SetCursor(Some(arrow));
            }
            let _ = DestroyCursor(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scaled_cursor_hotspot_and_bitmap() -> Result<()> {
        let mut png = Reader::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
        let c = Cursor::new(
            &CursorShape {
                hot_x: 3.,
                hot_y: 4.,
                width: 16.,
                height: 16.,
                png: png.into_inner(),
            },
            [1.5, 2.],
        )?;
        unsafe {
            let mut info = ICONINFO::default();
            GetIconInfo(HICON(c.handle().0), &mut info)?;
            let mut bitmap = BITMAP::default();
            let n = GetObjectW(
                info.hbmColor.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bitmap as *mut BITMAP).cast()),
            );
            let _ = DeleteObject(info.hbmColor.into());
            let _ = DeleteObject(info.hbmMask.into());
            assert!(n > 0);
            assert_eq!((info.xHotspot, info.yHotspot), (5, 8));
            assert_eq!((bitmap.bmWidth, bitmap.bmHeight), (24, 32));
        }
        Ok(())
    }
    #[test]
    fn rejects_bad_png() {
        assert!(
            Cursor::new(
                &CursorShape {
                    hot_x: 0.,
                    hot_y: 0.,
                    width: 16.,
                    height: 16.,
                    png: vec![0; 32]
                },
                [1., 1.]
            )
            .is_err()
        );
    }
}
