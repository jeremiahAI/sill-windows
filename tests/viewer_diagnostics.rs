//! Diagnostics must never echo pairing-code or scripted-text values.
#[test]
fn unknown_flags_do_not_echo_secrets() {
    let secret = "482913557208";
    for args in [
        vec!["list", "--code", secret],
        vec!["pair", "--host", "my-pc", "--code", secret, "--cod", secret],
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_sill-windows"))
            .arg("viewer")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains(secret));
        assert!(stderr.contains("unknown options"), "{stderr}");
    }
    let step: sill_viewer::input::Step =
        serde_json::from_value(serde_json::json!({"text":secret})).unwrap();
    assert_eq!(step.label(), "Text (redacted)");
}
