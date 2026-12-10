//! Passive Windows smoke test: host startup must not resolve viewer DLL imports.
#[cfg(windows)]
#[test]
fn host_starts_without_ffmpeg_beside_the_executable() {
    let directory = tempfile::tempdir().unwrap();
    let exe = directory.path().join("sill-windows.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_sill-windows"), &exe).unwrap();
    let output = std::process::Command::new(&exe)
        .arg("--selftest-protocol")
        .current_dir(directory.path())
        .env("PATH", std::env::var("SystemRoot").unwrap() + "\\System32")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Protocol self-test passed"));
}

#[cfg(windows)]
#[test]
fn viewer_reports_missing_adjacent_runtime_with_untrusted_cwd() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let exe = directory.path().join("sill-windows.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_sill-windows"), &exe).unwrap();
    std::fs::write(cwd.path().join("avcodec-62.dll"), b"not a DLL").unwrap();
    let output = std::process::Command::new(&exe)
        .arg("view")
        .current_dir(cwd.path())
        .env("PATH", cwd.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("FFmpeg runtime") || error.contains("cannot run as administrator"),
        "{error}"
    );
    assert_ne!(output.status.code(), Some(0xC06D007Eu32 as i32));
}
