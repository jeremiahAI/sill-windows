//! Regenerate the shared golden corpus: cargo run -p sill-core --example generate_fixtures
use p256::{
    ecdsa::SigningKey,
    pkcs8::{EncodePrivateKey, EncodePublicKey},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sill_core::{
    host_info::*,
    identity,
    payloads::*,
    wire::{Message, kind},
};
use std::{fs, path::Path};
const TIME: f64 = 1765300000.5;
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
async fn write(name: &str, mut m: Message, data: Value, note: &str) {
    m.timestamp = TIME;
    let mut bytes = vec![];
    m.write(&mut bytes).await.unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/wire");
    let mut meta = json!({"kind":m.kind,"timestamp":m.timestamp,"keyframe":m.keyframe,"note":note});
    let field = if m.kind == kind::CURSOR_SHAPE {
        "binary"
    } else {
        "payload"
    };
    meta[field] = data;
    fs::write(
        dir.join(format!("{name}.hex")),
        format!("{}\n", hex(&bytes)),
    )
    .unwrap();
    fs::write(
        dir.join(format!("{name}.json")),
        format!("{}\n", serde_json::to_string_pretty(&meta).unwrap()),
    )
    .unwrap();
}
async fn json_case(name: &str, kind: u8, value: &impl Serialize, note: &str) {
    write(
        name,
        Message::json(kind, value).unwrap(),
        serde_json::to_value(value).unwrap(),
        note,
    )
    .await;
}
#[tokio::main]
async fn main() {
    for (name, platform, keys, device) in [
        (
            "hello-windows-viewer",
            Some("windows"),
            Some("exact"),
            "my-pc",
        ),
        (
            "hello-macos-viewer",
            Some("macos"),
            Some("exact"),
            "MacBook Pro",
        ),
        (
            "hello-legacy-android",
            None,
            None,
            "Pixel Tablet (tangorpro)",
        ),
    ] {
        let hello = Hello {
            protocol: Some(1),
            app_version: Some("0.1.0".into()),
            build: Some("1".into()),
            device: Some(device.into()),
            platform: platform.map(str::to_owned),
            keys: keys.map(str::to_owned),
            text_focus: Some(1),
            audio: Some(vec!["aac-eld".into()]),
            ..Default::default()
        };
        json_case(
            name,
            kind::HELLO,
            &hello,
            if keys.is_some() {
                "Desktop viewer opts into literal GUI keys."
            } else {
                "Legacy Android omits platform and keys; selects Alias."
            },
        )
        .await;
    }
    let mut settings = HostSettings::new(Settings::default(), None);
    settings.stream = Some(RunningStream {
        width: 1920,
        height: 1080,
        fps: 60,
        mbps: 15,
        on_virtual_display: false,
    });
    json_case(
        "host-settings-windows",
        kind::HOST_SETTINGS,
        &settings,
        "Windows host settings with an active 1080p stream.",
    )
    .await;
    // Public test material, never a production identity. RFC6979 makes the signature deterministic.
    let key = SigningKey::from_bytes((&[1u8; 32]).into()).unwrap();
    let fp: [u8; 32] =
        Sha256::digest(key.verifying_key().to_public_key_der().unwrap().as_bytes()).into();
    let info = HostInfo {
        v: 1,
        mac_id: identity::mac_id(&fp),
        name: "my-pc".into(),
        issued_at: TIME,
        remote_access: true,
        remote_port: 7455,
        internet: false,
        os: Some("windows".into()),
        addresses: vec![HostAddress {
            host: "100.101.102.103".into(),
            port: Some(7455),
            kind: "vpn".into(),
            via: "Tailscale".into(),
        }],
    };
    // Match the host's serde_json::Value serialization before signing.
    let raw = serde_json::to_vec(&serde_json::to_value(&info).unwrap()).unwrap();
    let signed = sign(key.to_pkcs8_der().unwrap().as_bytes(), &raw).unwrap();
    json_case(
        "host-info-windows",
        kind::MAC_INFO,
        &signed,
        "Signed inner os=windows; P-256 test scalar is 32 bytes of 01.",
    )
    .await;
    json_case(
        "text-focus",
        kind::TEXT_FOCUS,
        &TextFocus {
            editable: true,
            secure: Some(false),
        },
        "An ordinary focused editable field.",
    )
    .await;
    for (name, usage, down, modifiers) in [
        ("key-cmd-c-down", 6, true, 1 << 20),
        ("key-cmd-c-up", 6, false, 1 << 20),
        ("key-lgui-down", 0xe3, true, 0),
    ] {
        json_case(
            name,
            kind::INPUT,
            &InputEvent::Key {
                hid_usage: usage,
                down,
                modifiers,
            },
            "Android key shape with USB HID usages and CGEventFlags bits.",
        )
        .await;
    }
    json_case(
        "scroll-wheel",
        kind::INPUT,
        &InputEvent::Scroll {
            x: 0.5,
            y: 0.5,
            dx: 0.,
            dy: -1.,
        },
        "A plain vertical Windows viewer wheel scroll.",
    )
    .await;
    let png = vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 6,
        0, 0, 0, 114, 182, 13, 36, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 248, 15, 4, 12, 80,
        0, 98, 255, 7, 0, 76, 197, 8, 248, 80, 114, 86, 20, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
        96, 130,
    ];
    let cursor = CursorShape {
        hot_x: 0.,
        hot_y: 0.,
        width: 2.,
        height: 2.,
        png,
    };
    let binary = json!({"hotX":cursor.hot_x,"hotY":cursor.hot_y,"width":cursor.width,"height":cursor.height,"png":hex(&cursor.png)});
    write(
        "cursor-shape",
        Message::new(kind::CURSOR_SHAPE, cursor.encode().unwrap()),
        binary,
        "A valid 2x2 RGBA PNG, hotspot at the upper left.",
    )
    .await;
}
