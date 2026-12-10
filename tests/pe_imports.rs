//! Check the linked executable, not build-script intentions or linker warnings.
#![cfg(windows)]

struct Pe<'a> {
    bytes: &'a [u8],
    directories: usize,
    sections: usize,
    section_count: usize,
}

impl<'a> Pe<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        assert_eq!(&bytes[..2], b"MZ");
        let pe = u32_at(bytes, 0x3c) as usize;
        assert_eq!(&bytes[pe..pe + 4], b"PE\0\0");
        let optional = pe + 24;
        let directory_offset = match u16_at(bytes, optional) {
            0x10b => 96,  // PE32
            0x20b => 112, // PE32+
            magic => panic!("unknown PE optional header {magic:x}"),
        };
        assert!(u32_at(bytes, optional + directory_offset - 4) > 13);
        Self {
            bytes,
            directories: optional + directory_offset,
            sections: optional + u16_at(bytes, pe + 20) as usize,
            section_count: u16_at(bytes, pe + 6) as usize,
        }
    }

    fn offset(&self, rva: u32) -> usize {
        for i in 0..self.section_count {
            let section = self.sections + i * 40;
            let start = u32_at(self.bytes, section + 12);
            let size = u32_at(self.bytes, section + 16);
            if let Some(relative) = rva.checked_sub(start)
                && relative < size
            {
                return (u32_at(self.bytes, section + 20) + relative) as usize;
            }
        }
        panic!("unmapped import RVA {rva:x}");
    }

    fn imports(&self, delay: bool) -> Vec<String> {
        let directory = self.directories + if delay { 13 * 8 } else { 8 };
        let rva = u32_at(self.bytes, directory);
        let size = u32_at(self.bytes, directory + 4) as usize;
        if rva == 0 {
            assert_eq!(size, 0);
            return Vec::new();
        }
        let start = self.offset(rva);
        let stride = if delay { 32 } else { 20 };
        let mut names = Vec::new();
        for descriptor in self.bytes[start..start + size].chunks_exact(stride) {
            if descriptor.iter().all(|b| *b == 0) {
                names.sort();
                return names;
            }
            if delay {
                assert_eq!(u32_at(descriptor, 0), 1, "expected RVA-based delay imports");
            }
            let name = self.offset(u32_at(descriptor, if delay { 4 } else { 12 }));
            let end = self.bytes[name..].iter().position(|b| *b == 0).unwrap();
            names.push(String::from_utf8(self.bytes[name..name + end].to_vec()).unwrap());
        }
        panic!("unterminated import descriptor table");
    }
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[test]
fn ffmpeg_is_only_in_the_delay_import_table() {
    // With `cargo test --release` this is target/release/sill-windows.exe.
    // Cargo builds it for this test, so a missing/stale release artifact cannot pass.
    let path = env!("CARGO_BIN_EXE_sill-windows");
    let bytes = std::fs::read(path).unwrap();
    let pe = Pe::new(&bytes);
    let normal = pe.imports(false);
    let delay = pe.imports(true);
    println!("{path}\nNormal imports: {normal:?}\nDelay imports: {delay:?}");
    assert!(!normal.is_empty(), "expected Windows system imports");
    for name in &normal {
        let lower = name.to_ascii_lowercase();
        assert!(
            ![
                "avcodec",
                "avutil",
                "swscale",
                "swresample",
                "avformat",
                "avfilter",
                "avdevice"
            ]
            .iter()
            .any(|prefix| lower.starts_with(prefix)),
            "FFmpeg must never be a startup dependency: {name}"
        );
    }
    for expected in ["avcodec-62.dll", "avutil-60.dll", "swscale-9.dll"] {
        assert!(
            delay.iter().any(|name| name.eq_ignore_ascii_case(expected)),
            "missing delay import {expected}: {delay:?}"
        );
    }
}
