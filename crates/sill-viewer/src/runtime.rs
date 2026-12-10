//! Required files in a distributable build; shared with the installer.
pub const FILES: &[&str] = &[
    "avcodec-62.dll",
    "avutil-60.dll",
    "swscale-9.dll",
    "swresample-6.dll",
    "FFmpeg-LICENSE.txt",
    "FFmpeg-COPYING.GPLv3",
    "FFmpeg-NOTICE.txt",
];
pub fn regular_nonempty(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if m.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
        m.is_file() && m.len() > 0
    })
}
/// Validate the entire payload before setup stops or replaces anything.
pub fn validate(directory: &std::path::Path) -> anyhow::Result<()> {
    for name in FILES {
        anyhow::ensure!(
            regular_nonempty(&directory.join(name)),
            "Missing FFmpeg runtime file {}. Distribute sill-windows.exe with all FFmpeg n8.1 LGPL shared DLLs and license/NOTICE files from target/release; rebuild with FFMPEG_DIR set to the shared distribution.",
            directory.join(name).display()
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_runtime_required() {
        let dir = tempfile::tempdir().unwrap();
        for name in FILES {
            assert!(validate(dir.path()).unwrap_err().to_string().contains(name));
            std::fs::write(dir.path().join(name), b"payload").unwrap();
        }
        validate(dir.path()).unwrap();
    }
}

#[cfg(windows)]
static TEST_DIRECTORY: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Tests only: cargo runs test binaries from its build dir, away from the DLLs that
/// build.rs places in the profile dir. Points the loader at the nearest ancestor
/// holding them. Must run before the first decoder is created.
#[cfg(windows)]
#[doc(hidden)]
pub fn use_cargo_profile_dir_for_tests() {
    if let Some(d) = std::env::current_exe().ok().and_then(|exe| {
        exe.ancestors()
            .find(|d| d.join("avcodec-62.dll").exists())
            .map(std::path::Path::to_path_buf)
    }) {
        let _ = TEST_DIRECTORY.set(d);
    }
}

/// Restrict delay-load dependency search and explicitly load every adjacent DLL.
/// Keep modules loaded for process lifetime so a later decode cannot fall back to PATH.
#[cfg(windows)]
pub fn initialize() -> anyhow::Result<()> {
    static READY: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    let result = READY.get_or_init(|| {
        (|| -> anyhow::Result<()> {
            use std::os::windows::ffi::OsStrExt;
            use windows::{Win32::System::LibraryLoader::*, core::PCWSTR};
            unsafe {
                SetDefaultDllDirectories(
                    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )?;
            }
            let exe = std::env::current_exe()?;
            let directory = match TEST_DIRECTORY.get() {
                Some(d) => d.as_path(),
                None => exe.parent().unwrap(),
            };
            for name in FILES.iter().filter(|n| n.ends_with(".dll")) {
                anyhow::ensure!(regular_nonempty(&directory.join(name)), "Missing or invalid adjacent FFmpeg runtime file {name}. Reinstall Sill with its FFmpeg DLLs.");
            }
            // Dependencies first; explicit absolute paths avoid CWD/PATH lookup.
            for name in [
                "avutil-60.dll",
                "swresample-6.dll",
                "swscale-9.dll",
                "avcodec-62.dll",
            ] {
                let path: Vec<u16> = directory
                    .join(name)
                    .as_os_str()
                    .encode_wide()
                    .chain(Some(0))
                    .collect();
                unsafe {
                    LoadLibraryExW(
                        PCWSTR(path.as_ptr()),
                        None,
                        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                    )
                }
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Could not load adjacent FFmpeg runtime {name}: {e}. Reinstall Sill."
                    )
                })?;
            }
            Ok(())
        })()
        .map_err(|e| format!("{e:#}"))
    });
    result.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// Stage the complete payload before changing any installed file. Swaps preserve
/// backups until every file succeeds; failure restores the entire old payload.
pub fn install_payload(
    source: &std::path::Path,
    destination: &std::path::Path,
    names: &[&str],
    secure: impl Fn(&std::path::Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    install_with(source, destination, names, secure, |a, b| {
        std::fs::rename(a, b)
    })
}
fn install_with(
    source: &std::path::Path,
    destination: &std::path::Path,
    names: &[&str],
    secure: impl Fn(&std::path::Path) -> anyhow::Result<()>,
    rename: impl Fn(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use std::fs;
    let context =
        "Could not replace Sill viewer runtime; close Connect and all stream windows and retry";
    let stage = tempfile::Builder::new()
        .prefix(".runtime-")
        .tempdir_in(destination)?;
    let mut pending = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let from = source.join(name);
        let to = destination.join(name);
        if fs::symlink_metadata(&to).is_ok() {
            ensure!(
                regular_nonempty(&to),
                "Refusing invalid/reparse-point destination {}",
                to.display()
            );
            if fs::canonicalize(&from)? == fs::canonicalize(&to)? {
                continue;
            }
            secure(&to)?;
        }
        ensure!(
            regular_nonempty(&from),
            "Invalid payload file {}",
            from.display()
        );
        let staged = stage.path().join(format!("{i}.new"));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        std::io::copy(&mut fs::File::open(&from)?, &mut file).context(context)?;
        file.sync_all()?;
        drop(file);
        secure(&staged)?;
        pending.push((staged, to, stage.path().join(format!("{i}.old"))));
    }
    let mut done = Vec::new();
    for (staged, to, backup) in &pending {
        let existed = fs::symlink_metadata(to).is_ok();
        let result = (|| -> std::io::Result<()> {
            if existed {
                rename(to, backup)?;
            }
            rename(staged, to)
        })();
        if let Err(error) = result {
            // Include the current file: its old version may already be aside.
            done.push((to, backup, existed));
            let mut failed = Vec::new();
            for (target, old, was_present) in done.into_iter().rev() {
                if old.exists() {
                    if target.exists()
                        && let Err(e) = fs::remove_file(target)
                    {
                        failed.push(e.to_string());
                        continue;
                    }
                    if let Err(e) = fs::rename(old, target) {
                        failed.push(e.to_string());
                    }
                } else if !was_present
                    && target.exists()
                    && let Err(e) = fs::remove_file(target)
                {
                    failed.push(e.to_string());
                }
            }
            if !failed.is_empty() {
                let recovery = stage.keep();
                anyhow::bail!(
                    "{context}: {error}. Rollback needs recovery from {}: {}",
                    recovery.display(),
                    failed.join("; ")
                );
            }
            return Err(error).context(context);
        }
        done.push((to, backup, existed));
    }
    Ok(())
}
#[cfg(test)]
mod install_tests {
    use super::*;
    #[test]
    fn empty_and_symlink_runtime_rejected() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(FILES[0]);
        std::fs::write(&path, b"").unwrap();
        assert!(!regular_nonempty(&path));
        #[cfg(unix)]
        {
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(d.path().join("missing"), &path).unwrap();
            assert!(!regular_nonempty(&path));
            std::fs::write(d.path().join("missing"), b"dll").unwrap();
            assert!(!regular_nonempty(&path));
        }
    }
    #[test]
    fn payload_self_repair_alias_and_failed_swap_are_lossless() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        for name in ["exe", "dll"] {
            std::fs::write(src.path().join(name), b"new").unwrap();
            std::fs::write(dst.path().join(name), b"old").unwrap();
        }
        let count = std::cell::Cell::new(0);
        let result = install_with(
            src.path(),
            dst.path(),
            &["exe", "dll"],
            |_| Ok(()),
            |a, b| {
                count.set(count.get() + 1);
                if count.get() == 4 {
                    return Err(std::io::Error::from_raw_os_error(32));
                }
                std::fs::rename(a, b)
            },
        );
        assert!(result.unwrap_err().to_string().contains("close Connect"));
        for name in ["exe", "dll"] {
            assert_eq!(std::fs::read(dst.path().join(name)).unwrap(), b"old");
        }
        install_payload(src.path(), dst.path(), &["exe", "dll"], |_| Ok(())).unwrap();
        #[cfg(unix)]
        {
            let alias = src.path().join("alias");
            std::os::unix::fs::symlink(dst.path(), &alias).unwrap();
            install_payload(&alias, dst.path(), &["exe", "dll"], |_| Ok(())).unwrap();
        }
        assert_eq!(std::fs::read(dst.path().join("dll")).unwrap(), b"new");
    }
    #[cfg(unix)]
    #[test]
    fn dangling_destination_does_not_write_outside_install() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let outside = src.path().join("outside");
        std::fs::write(src.path().join("dll"), b"new").unwrap();
        std::os::unix::fs::symlink(&outside, dst.path().join("dll")).unwrap();
        assert!(install_payload(src.path(), dst.path(), &["dll"], |_| Ok(())).is_err());
        assert!(!outside.exists());
    }
}
