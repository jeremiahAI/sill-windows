use std::path::PathBuf;
fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ff = PathBuf::from(
        std::env::var_os("FFMPEG_DIR")
            .expect("FFMPEG_DIR must name the FFmpeg 8.1 shared distribution"),
    );
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let target_triple = std::env::var("TARGET").unwrap();
    assert!(target_triple.ends_with("-msvc"), "FFmpeg requires MSVC");
    let machine = match std::env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "x86_64" => "X64",
        "x86" => "X86",
        "aarch64" => "ARM64",
        arch => panic!("unsupported FFmpeg architecture: {arch}"),
    };
    // The shared distribution's .lib files are GNU archives containing literal
    // .idata sections. LINK copies those normal imports without recognizing
    // /DELAYLOAD (LNK4199). Generate MSVC short import records instead; distinct
    // names and no search path to ff/lib prevent silently using the GNU libs.
    println!("cargo:rustc-link-search=native={}", out.display());
    for (lib, dll) in [
        ("avcodec", "avcodec-62.dll"),
        ("avutil", "avutil-60.dll"),
        ("swscale", "swscale-9.dll"),
    ] {
        let def = ff.join("lib").join(dll.replace(".dll", ".def"));
        println!("cargo:rerun-if-changed={}", def.display());
        let output = find_msvc_tools::find(&target_triple, "lib.exe")
            .expect("MSVC lib.exe is required to generate delay-loadable FFmpeg import libraries")
            .arg("/NOLOGO")
            .arg(format!("/MACHINE:{machine}"))
            .arg(format!("/DEF:{}", def.display()))
            .arg(format!("/NAME:{dll}"))
            .arg(format!(
                "/OUT:{}",
                out.join(format!("sill_ffmpeg_{lib}.lib")).display()
            ))
            .output()
            .expect("run MSVC lib.exe");
        assert!(
            output.status.success(),
            "MSVC FFmpeg import library generation failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        println!("cargo:rustc-link-lib=dylib=sill_ffmpeg_{lib}");
        println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
    }
    println!("cargo:rustc-link-lib=delayimp");
    let profile = std::env::var("PROFILE").unwrap();
    let target = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == profile.as_str()))
        .expect("Cargo profile directory");
    for name in [
        "avcodec-62.dll",
        "avutil-60.dll",
        "swscale-9.dll",
        "swresample-6.dll",
    ] {
        let from = ff.join("bin").join(name);
        println!("cargo:rerun-if-changed={}", from.display());
        for to in [target.join(name), target.join("deps").join(name)] {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(&from, &to)
                .unwrap_or_else(|e| panic!("copy {} -> {}: {e}", from.display(), to.display()));
        }
    }
    let notices = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../../third_party/ffmpeg");
    for (source, name) in [
        ("LICENSE.txt", "FFmpeg-LICENSE.txt"),
        ("COPYING.GPLv3", "FFmpeg-COPYING.GPLv3"),
        ("NOTICE.txt", "FFmpeg-NOTICE.txt"),
    ] {
        let source = notices.join(source);
        println!("cargo:rerun-if-changed={}", source.display());
        std::fs::copy(&source, target.join(name)).unwrap();
    }
}
