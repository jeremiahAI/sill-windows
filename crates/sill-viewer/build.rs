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
    println!(
        "cargo:rustc-link-search=native={}",
        ff.join("lib").display()
    );
    for lib in ["avcodec", "avutil", "swscale"] {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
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
}
