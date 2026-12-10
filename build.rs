fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=app.rc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // Only the view child resolves these imports. The host, service, setup
        // and secure helper must start even when the viewer runtime is absent.
        println!("cargo:rustc-link-lib=delayimp");
        for name in ["avcodec-62.dll", "avutil-60.dll", "swscale-9.dll"] {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{name}");
        }
    }
    if cfg!(windows) && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("app.rc", embed_resource::NONE)
            .manifest_required()
            .unwrap();
    }
}
