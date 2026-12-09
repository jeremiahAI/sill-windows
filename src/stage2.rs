//! Platform-independent stage 2 wire shapes, checked against the unmodified Kotlin client.
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::DecodePrivateKey,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub const CLIP_TEXT_CAP: usize = 256 * 1024;
pub const CONTROL_CAP: usize = 1024 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppInfo {
    pub name: String,
    #[serde(rename = "bundleID")]
    pub bundle_id: String,
}
pub fn dedup_apps(apps: &mut Vec<AppInfo>) {
    let mut seen = std::collections::HashSet::new();
    apps.retain(|a| seen.insert(a.bundle_id.clone()));
}
pub fn next_display_index(index: usize, count: usize) -> usize {
    let n = count.max(1);
    (index.min(n - 1) + 1) % n
}
pub fn address_literal(address: &str) -> String {
    if address.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{address}]")
    } else {
        address.into()
    }
}
/// Permanent content failures are consumed once; lock contention has a bounded retry budget.
#[derive(Default)]
pub struct ClipboardReadProgress {
    pub sequence: u32,
    pub attempts: u8,
}
impl ClipboardReadProgress {
    pub fn complete(&mut self, current: u32, transient: bool) -> bool {
        self.attempts += 1;
        if !transient || self.attempts >= 5 {
            self.sequence = current;
            self.attempts = 0;
            true
        } else {
            false
        }
    }
}
#[derive(Deserialize)]
pub struct LaunchApp {
    #[serde(rename = "bundleID")]
    pub bundle_id: String,
}
#[derive(Deserialize)]
pub struct WindowCommand {
    pub id: u32,
    pub action: String,
}

pub fn cursor_blob(hot_x: f32, hot_y: f32, width: f32, height: f32, png: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        [hot_x, hot_y, width, height].iter().all(|v| v.is_finite()) && width > 0. && height > 0.,
        "invalid cursor dimensions"
    );
    ensure!(
        !png.is_empty() && png.len() <= CONTROL_CAP - 16,
        "cursor PNG size"
    );
    let mut blob = Vec::with_capacity(16 + png.len());
    for v in [hot_x, hot_y, width, height] {
        blob.extend(v.to_be_bytes());
    }
    blob.extend(png);
    Ok(blob)
}
pub fn icon_blob(bundle_id: &str, png: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        bundle_id.len() <= u16::MAX as usize
            && !png.is_empty()
            && bundle_id.len() + png.len() + 2 <= CONTROL_CAP,
        "icon size"
    );
    let mut blob = (bundle_id.len() as u16).to_be_bytes().to_vec();
    blob.extend(bundle_id.as_bytes());
    blob.extend(png);
    Ok(blob)
}
pub fn discovery_txt(key: &[u8; 32], nonce: &[u8; 6]) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("p".into(), "1".into()),
        ("r".into(), crate::pairing::recognition_tag(key, nonce)),
    ])
}
pub fn signed_info(private_key: &[u8], info: &[u8]) -> Result<Value> {
    let key = SigningKey::from_pkcs8_der(private_key)?;
    let sig: Signature = key.sign(info);
    Ok(
        json!({"info":STANDARD.encode(info), "key":STANDARD.encode(key.verifying_key().to_encoded_point(false).as_bytes()), "sig":STANDARD.encode(sig.to_der().as_bytes())}),
    )
}
pub fn usable_addresses(lines: &str) -> Vec<String> {
    use std::net::IpAddr;
    let mut addresses: Vec<_> = lines
        .lines()
        .filter_map(|s| s.trim().parse::<IpAddr>().ok())
        .filter(|ip| match ip {
            IpAddr::V4(a) => {
                !a.is_loopback() && !a.is_unspecified() && !a.is_link_local() && !a.is_multicast()
            }
            IpAddr::V6(a) => {
                !a.is_loopback()
                    && !a.is_unspecified()
                    && !a.is_unicast_link_local()
                    && !a.is_multicast()
            }
        })
        .map(|a| a.to_string())
        .collect();
    addresses.sort_by_key(|s| (!is_vpn(s), s.clone()));
    addresses.dedup();
    addresses
}
pub fn is_vpn(host: &str) -> bool {
    host.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|a| a.octets()[0] == 100 && (64..=127).contains(&a.octets()[1]))
        || host.starts_with("fd7a:115c:a1e0:")
        || host.ends_with(".ts.net")
}
pub fn pointer_report(seen: u64, inside: bool, x: f64, y: f64) -> Value {
    let inside = inside && x.is_finite() && y.is_finite();
    if inside {
        json!({"inside":true,"seen":seen,"x":((x*10000.).round()/10000.).clamp(0.,0.9999),"y":((y*10000.).round()/10000.).clamp(0.,0.9999)})
    } else {
        json!({"inside":false,"seen":seen})
    }
}
pub fn mac_info(
    id: &crate::identity::Identity,
    name: &str,
    addresses: &[String],
    port: u16,
) -> Result<Value> {
    let addresses: Vec<_> = addresses.iter().map(|host| {
        let vpn=is_vpn(host);
        json!({"host":host,"port":port,"kind":if vpn {"vpn"}else{"lan"},"via":if vpn {"Tailscale"}else{"Windows"}})
    }).collect();
    signed_info(
        &id.private_key,
        &serde_json::to_vec(
            &json!({"v":1,"macID":crate::identity::mac_id(&id.fingerprint),"name":name,"issuedAt":crate::wire::now(),"remoteAccess":true,"remotePort":port,"internet":false,"addresses":addresses}),
        )?,
    )
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Clipboard {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepts: Option<u32>,
}
impl Clipboard {
    pub fn validate(&self) -> Result<()> {
        if self.stop == Some(true) {
            return Ok(());
        }
        ensure!(
            self.text.as_ref().is_none_or(|s| s.len() <= CLIP_TEXT_CAP),
            "clipboard text too long"
        );
        if let Some(s) = &self.image {
            ensure!(
                STANDARD.decode(s)?.len() <= 700 * 1024,
                "clipboard image too long"
            );
        }
        ensure!(
            serde_json::to_vec(self)?.len() <= CONTROL_CAP,
            "clipboard JSON too long"
        );
        Ok(())
    }
    pub fn has_content(&self) -> bool {
        self.text.as_ref().is_some_and(|s| !s.is_empty()) || self.image.is_some()
    }
}
/// Suppress the exact Windows sequence just written, not the next unrelated local copy.
#[derive(Default)]
pub struct ClipboardEcho {
    applied: Option<u32>,
}
impl ClipboardEcho {
    pub fn applied(&mut self, sequence: u32) {
        self.applied = Some(sequence);
    }
    pub fn suppress(&mut self, sequence: u32) -> bool {
        let same = self.applied == Some(sequence);
        self.applied = None;
        same
    }
}
#[derive(Default)]
pub struct ClipboardSubscription {
    pub active: bool,
    pub images: bool,
    arrivals: VecDeque<Instant>,
}
impl ClipboardSubscription {
    pub fn receive(&mut self, clip: &Clipboard, now: Instant) -> Result<bool> {
        // stop is unconditional, including when the rate limit has been exhausted.
        if clip.stop == Some(true) {
            self.active = false;
            self.images = false;
            return Ok(false);
        }
        clip.validate()?;
        self.arrivals
            .retain(|t| now.duration_since(*t) < Duration::from_secs(1));
        ensure!(self.arrivals.len() < 4, "clipboard rate limit");
        self.arrivals.push_back(now);
        self.active = true;
        if let Some(accepts) = clip.accepts {
            self.images = accepts >= 2;
        }
        Ok(clip.has_content())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuNode {
    pub id: String,
    pub title: String,
    pub enabled: bool,
    pub separator: bool,
    pub checked: bool,
    pub shortcut: Option<String>,
    pub children: Vec<MenuNode>,
    pub more: usize,
    pub submenu: bool,
    pub command: Option<u32>,
}
impl MenuNode {
    pub fn wire(&self) -> Value {
        if self.separator {
            return json!({"separator":true});
        }
        let mut v =
            json!({"id":self.id,"title":self.title,"enabled":self.enabled,"submenu":self.submenu});
        if self.checked {
            v["mark"] = json!("✓");
        }
        if let Some(key) = &self.shortcut {
            v["key"] = json!(key);
        }
        v
    }
}
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct MenuTree {
    pub window: u32,
    pub nodes: Vec<MenuNode>,
}
impl MenuTree {
    /// Children and check marks can change during WM_INITMENU/UIA expansion without invalidating peers.
    pub fn refresh(&mut self, next: Self, target: Option<&str>) -> bool {
        let signature = |tree: &Self| {
            tree.nodes
                .iter()
                .map(|n| (&n.id, &n.title, n.enabled))
                .map(|(id, t, e)| (id.clone(), t.clone(), e))
                .collect::<Vec<_>>()
        };
        let moved = target.is_some_and(|path| self.path_titles(path) != next.path_titles(path));
        let changed = self.window != next.window || signature(self) != signature(&next) || moved;
        *self = next;
        changed
    }
    /// Includes ancestor titles and ignores volatile enabled/check state.
    pub fn path_titles(&self, id: &str) -> Option<Vec<String>> {
        let mut nodes = &self.nodes;
        let mut titles = vec![];
        let mut prefix = String::new();
        for part in id.split('.') {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            let node = nodes.iter().find(|n| n.id == prefix)?;
            titles.push(node.title.clone());
            nodes = &node.children;
        }
        Some(titles)
    }
    pub fn find(&self, id: &str) -> Option<&MenuNode> {
        fn search<'a>(nodes: &'a [MenuNode], id: &str, enabled: bool) -> Option<&'a MenuNode> {
            for n in nodes {
                if n.id == id {
                    return (enabled && n.enabled && !n.separator).then_some(n);
                }
                if let Some(n) = search(&n.children, id, enabled && n.enabled) {
                    return Some(n);
                }
            }
            None
        }
        search(&self.nodes, id, true)
    }
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(format!("{self:?}").as_bytes()).into()
    }
    pub fn top(&self, version: u64, token: Option<u64>, app: &str, bundle: &str) -> Value {
        let mut v = json!({"version":version,"app":app,"bundleID":bundle,"menus":self.nodes.iter().map(MenuNode::wire).collect::<Vec<_>>()});
        if let Some(t) = token {
            v["answering"] = json!(t);
        }
        v
    }
    pub fn reply(&self, version: u64, request: &MenuRequest, press: bool) -> Value {
        let mut reply = json!({"version":version,"answering":request.token});
        let node = request.id.as_deref().and_then(|id| self.find(id));
        let valid = request.version == Some(version)
            && node.is_some_and(|n| request.title.as_ref() == Some(&n.title));
        if !valid {
            reply["stale"] = json!(true);
            reply["note"] = json!("The menus changed. Open the menu again.");
            if press {
                reply["pressed"] = json!(false);
            } else {
                reply["menu"] = json!(request.id);
            }
        } else if press {
            reply["pressed"] = json!(node.unwrap().command.is_some() || node.unwrap().submenu);
        } else {
            let n = node.unwrap();
            reply["menu"] = json!(n.id);
            reply["items"] = json!(
                n.children
                    .iter()
                    .take(500)
                    .map(MenuNode::wire)
                    .collect::<Vec<_>>()
            );
            let more = n.more + n.children.len().saturating_sub(500);
            if more > 0 {
                reply["more"] = json!(more);
            }
        }
        reply
    }
}
#[derive(Clone, Deserialize)]
pub struct MenuRequest {
    pub token: Option<u64>,
    pub version: Option<u64>,
    pub id: Option<String>,
    pub title: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_envelope_public_key_matches_the_tls_certificate() {
        use p256::{
            ecdsa::{VerifyingKey, signature::Verifier},
            pkcs8::EncodePublicKey,
        };
        let dir = tempfile::tempdir().unwrap();
        let identity = crate::identity::Identity::load(dir.path()).unwrap();
        let value = mac_info(&identity, "my-pc", &["100.101.102.103".into()], 7455).unwrap();
        let key = STANDARD.decode(value["key"].as_str().unwrap()).unwrap();
        let public = p256::PublicKey::from_sec1_bytes(&key).unwrap();
        let fingerprint: [u8; 32] =
            Sha256::digest(public.to_public_key_der().unwrap().as_bytes()).into();
        assert_eq!(fingerprint, identity.fingerprint);
        let info = STANDARD.decode(value["info"].as_str().unwrap()).unwrap();
        let sig =
            Signature::from_der(&STANDARD.decode(value["sig"].as_str().unwrap()).unwrap()).unwrap();
        VerifyingKey::from(public).verify(&info, &sig).unwrap();
        let info: Value = serde_json::from_slice(&info).unwrap();
        assert_eq!(
            info["macID"],
            crate::identity::mac_id(&identity.fingerprint)
        );
        assert_eq!(info["addresses"][0]["kind"], "vpn");
        assert_eq!(info["remotePort"], 7455);
    }
    #[test]
    fn current_addresses_filter_loopback_link_local_and_prioritize_tailscale() {
        assert_eq!(
            usable_addresses(
                "127.0.0.1\n169.254.1.1\n::1\nfe80::1\n192.168.1.2\n100.101.102.103\nfd7a:115c:a1e0::1\n192.168.1.2\n0.0.0.0\n::\n"
            ),
            vec!["100.101.102.103", "fd7a:115c:a1e0::1", "192.168.1.2"]
        );
        assert!(!is_vpn("100.10.1.2"));
        assert!(is_vpn("100.100.1.2"));
    }
    #[test]
    fn physical_pointer_reports_exact_count_and_omit_outside_coordinates() {
        assert_eq!(
            pointer_report(12, true, 0.421333, 0.187333),
            json!({"inside":true,"seen":12,"x":0.4213,"y":0.1873})
        );
        assert_eq!(
            pointer_report(13, false, 0.5, 0.5),
            json!({"inside":false,"seen":13})
        );
        assert_eq!(pointer_report(14, true, 0.999999, 0.)["x"], 0.9999);
    }
    #[test]
    fn clipboard_images_require_explicit_subscription_capability() {
        let mut subscription = ClipboardSubscription::default();
        let now = Instant::now();
        subscription.receive(&Clipboard::default(), now).unwrap();
        assert!(subscription.active);
        assert!(!subscription.images);
        subscription
            .receive(
                &Clipboard {
                    accepts: Some(2),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        assert!(subscription.images);
        subscription
            .receive(
                &Clipboard {
                    stop: Some(true),
                    accepts: Some(2),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        assert!(!subscription.active);
        assert!(
            Clipboard {
                image: Some("!!!!".into()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn menu_parent_disabling_title_changes_and_separators_refuse_actions() {
        let child = MenuNode {
            id: "0.0".into(),
            title: "Save".into(),
            enabled: true,
            separator: false,
            checked: true,
            shortcut: Some("Ctrl+S".into()),
            more: 0,
            children: vec![],
            submenu: false,
            command: Some(5),
        };
        let mut tree = MenuTree {
            window: 1,
            nodes: vec![MenuNode {
                id: "0".into(),
                title: "File".into(),
                enabled: false,
                separator: false,
                checked: false,
                shortcut: None,
                more: 0,
                children: vec![child],
                submenu: true,
                command: None,
            }],
        };
        assert!(tree.find("0.0").is_none());
        tree.nodes[0].enabled = true;
        let request = MenuRequest {
            token: Some(1),
            version: Some(1),
            id: Some("0.0".into()),
            title: Some("Old title".into()),
        };
        assert_eq!(tree.reply(1, &request, true)["pressed"], false);
        tree.nodes[0].children[0].separator = true;
        assert!(tree.find("0.0").is_none());
        assert_eq!(tree.nodes[0].children[0].wire(), json!({"separator":true}));
    }
    #[test]
    fn txt_matches_protocol_vector() {
        let txt = discovery_txt(&[0x11; 32], &[0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6]);
        assert_eq!(
            txt,
            BTreeMap::from([
                ("p".into(), "1".into()),
                ("r".into(), "oaKjpKWmL4V47Ctm".into())
            ])
        );
    }
    #[test]
    fn cursor_and_icon_kotlin_byte_layout() {
        let b = cursor_blob(1., 2., 16., 32., b"PNG").unwrap();
        assert_eq!(&b[..4], &[0x3f, 0x80, 0, 0]);
        assert_eq!(&b[12..16], &32f32.to_be_bytes());
        assert_eq!(&b[16..], b"PNG");
        assert_eq!(icon_blob("é", b"P").unwrap(), vec![0, 2, 0xc3, 0xa9, b'P']);
        assert!(cursor_blob(0., 0., f32::NAN, 1., b"P").is_err());
    }
    #[test]
    fn app_list_is_array_with_exact_bundle_id() {
        assert_eq!(
            serde_json::to_value([AppInfo {
                name: "Settings".into(),
                bundle_id: "A!B".into()
            }])
            .unwrap(),
            json!([{"name":"Settings","bundleID":"A!B"}])
        );
    }
    #[test]
    fn signed_info_standard_base64_der_and_exact_bytes() {
        use p256::ecdsa::{VerifyingKey, signature::Verifier};
        // Same JSON shape as PROTOCOL 2.8; the spec has no fixed signature vector.
        let key = SigningKey::from_bytes((&[1u8; 32]).into()).unwrap();
        use p256::pkcs8::EncodePrivateKey;
        let info = br#"{"v":1,"macID":"9MAGJQ55FET6EQ97","name":"Work PC","issuedAt":1765140000.123,"remoteAccess":true,"remotePort":7455,"internet":false,"addresses":[]}"#;
        let v = signed_info(key.to_pkcs8_der().unwrap().as_bytes(), info).unwrap();
        assert_eq!(STANDARD.decode(v["info"].as_str().unwrap()).unwrap(), info);
        let public = STANDARD.decode(v["key"].as_str().unwrap()).unwrap();
        assert_eq!(public.len(), 65);
        assert_eq!(public[0], 4);
        let sig =
            Signature::from_der(&STANDARD.decode(v["sig"].as_str().unwrap()).unwrap()).unwrap();
        let verifier = VerifyingKey::from_sec1_bytes(&public).unwrap();
        verifier.verify(info, &sig).unwrap();
        assert!(verifier.verify(b"changed", &sig).is_err());
        assert!(v["key"].as_str().unwrap().ends_with('='));
    }
    #[test]
    fn clipboard_caps_stop_rate_and_echo() {
        let mut s = ClipboardSubscription::default();
        let now = Instant::now();
        for _ in 0..4 {
            s.receive(&Clipboard::default(), now).unwrap();
        }
        assert!(s.receive(&Clipboard::default(), now).is_err());
        s.receive(
            &Clipboard {
                stop: Some(true),
                text: Some("x".repeat(CLIP_TEXT_CAP + 1)),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        assert!(!s.active);
        assert!(
            Clipboard {
                text: Some("é".repeat(CLIP_TEXT_CAP / 2 + 1)),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Clipboard {
                text: Some("\u{1}".repeat(CLIP_TEXT_CAP)),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        let mut e = ClipboardEcho::default();
        e.applied(10);
        assert!(e.suppress(10));
        assert!(!e.suppress(11));
        e.applied(12);
        assert!(!e.suppress(13));
    }
    #[test]
    fn menus_shape_shortcuts_and_stale_identity() {
        let node = MenuNode {
            id: "0".into(),
            title: "File".into(),
            enabled: true,
            separator: false,
            checked: false,
            shortcut: Some("Ctrl+F".into()),
            more: 0,
            children: vec![],
            submenu: false,
            command: Some(42),
        };
        let tree = MenuTree {
            window: 1,
            nodes: vec![node],
        };
        let request = MenuRequest {
            token: Some(5),
            version: Some(2),
            id: Some("0".into()),
            title: Some("File".into()),
        };
        assert_eq!(tree.reply(2, &request, true)["pressed"], true);
        assert_eq!(tree.reply(3, &request, true)["pressed"], false);
        let top = tree.top(2, Some(5), "App", "id");
        assert!(top["menus"].is_array());
        assert_eq!(top["menus"][0]["key"], "Ctrl+F");
        assert_eq!(top["answering"], 5);
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    fn node(id: &str, title: &str) -> MenuNode {
        MenuNode {
            id: id.into(),
            title: title.into(),
            enabled: true,
            separator: false,
            checked: false,
            shortcut: None,
            children: vec![],
            more: 0,
            submenu: false,
            command: Some(1),
        }
    }
    fn fixture() -> MenuTree {
        let mut file = node("0", "File");
        file.submenu = true;
        file.command = None;
        file.children = vec![node("0.0", "Open")];
        MenuTree {
            window: 1,
            nodes: vec![file],
        }
    }
    #[test]
    fn dedup_aliases_with_different_sorted_names() {
        let mut apps = vec![("Alpha", "id"), ("Middle", "other"), ("Zeta", "id")]
            .into_iter()
            .map(|(name, id)| AppInfo {
                name: name.into(),
                bundle_id: id.into(),
            })
            .collect();
        dedup_apps(&mut apps);
        assert_eq!(
            apps.iter()
                .map(|a| a.bundle_id.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "other"]
        );
    }
    #[test]
    fn menu_reply_omits_zero_more_and_failed_items() {
        let mut tree = fixture();
        let query = MenuRequest {
            token: Some(2),
            version: Some(1),
            id: Some("0".into()),
            title: Some("File".into()),
        };
        let reply = tree.reply(1, &query, false);
        assert!(reply["items"].is_array());
        assert!(reply.get("more").is_none());
        assert!(tree.reply(2, &query, false).get("items").is_none());
        tree.nodes[0].more = 823;
        assert_eq!(tree.reply(1, &query, false)["more"], 823);
    }
    #[test]
    fn menu_children_refresh_without_invalidating_version() {
        let mut tree = fixture();
        let mut next = tree.clone();
        next.nodes[0].children[0].checked = true;
        next.nodes[0].children[0].enabled = false;
        next.nodes[0].children.push(node("0.1", "Save"));
        assert!(!tree.refresh(next, Some("0.0")));
        assert!(tree.nodes[0].children[0].checked);
        assert!(!tree.nodes[0].children[0].enabled);
        let mut next = tree.clone();
        next.nodes[0].children[0].title = "New item".into();
        assert!(tree.refresh(next, Some("0.0")));
    }
    #[test]
    fn menu_top_signature_and_requested_ancestors_invalidate() {
        let mut tree = fixture();
        let mut next = tree.clone();
        next.nodes[0].enabled = false;
        assert!(tree.refresh(next, None));
        let mut tree = fixture();
        let mut next = tree.clone();
        next.window = 2;
        assert!(tree.refresh(next, None));
        let mut tree = fixture();
        let mut submenu = node("0.0", "Recent");
        submenu.submenu = true;
        submenu.children.push(node("0.0.0", "Document"));
        tree.nodes[0].children = vec![submenu];
        let mut next = tree.clone();
        next.nodes[0].children[0].title = "Other".into();
        assert!(tree.refresh(next, Some("0.0.0")));
    }
    #[test]
    fn clipboard_permanent_rejection_consumes_sequence_once() {
        let mut read = ClipboardReadProgress {
            sequence: 11,
            attempts: 0,
        };
        assert!(read.complete(12, false));
        assert_eq!(read.sequence, 12);
        assert_eq!(read.attempts, 0);
    }
    #[test]
    fn clipboard_lock_retry_budget_advances_sequence() {
        let mut read = ClipboardReadProgress {
            sequence: 11,
            attempts: 0,
        };
        for _ in 0..4 {
            assert!(!read.complete(12, true));
            assert_eq!(read.sequence, 11);
        }
        assert!(read.complete(12, true));
        assert_eq!(read.sequence, 12);
    }
    #[test]
    fn clipboard_text_paste_keeps_negotiated_image_capability() {
        let mut sub = ClipboardSubscription::default();
        let now = Instant::now();
        sub.receive(
            &Clipboard {
                accepts: Some(2),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        sub.receive(
            &Clipboard {
                text: Some("paste".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        assert!(sub.images);
        sub.receive(
            &Clipboard {
                accepts: Some(1),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        assert!(!sub.images);
    }
    #[test]
    fn monitor_removal_clamps_before_cycling() {
        assert_eq!(next_display_index(2, 2), 0);
        assert_eq!(next_display_index(0, 2), 1);
        assert_eq!(next_display_index(8, 0), 0);
    }
    #[test]
    fn ipv6_pairing_addresses_use_brackets() {
        assert_eq!(address_literal("fd7a:115c:a1e0::1"), "[fd7a:115c:a1e0::1]");
        assert_eq!(address_literal("100.101.102.103"), "100.101.102.103");
        let window = crate::pairing::PairingWindow::new(&[0; 32]);
        assert!(
            window
                .link(&[0; 32], "host", &["::1".into()])
                .contains("&a=%5B::1%5D")
        );
    }
}

pub fn uia_text_focus(
    is_edit: bool,
    is_document: bool,
    read_only: Option<bool>,
    text_edit: bool,
    password: bool,
) -> (bool, bool) {
    let editable = read_only != Some(true)
        && (is_edit || password || (is_document && (read_only == Some(false) || text_edit)));
    (editable, editable && password)
}
#[cfg(test)]
mod focus_tests {
    use super::uia_text_focus as focus;
    #[test]
    fn authoritative_uia_respects_readonly_passwords_and_noneditable_controls() {
        assert_eq!(focus(true, false, Some(true), false, true), (false, false));
        assert_eq!(focus(false, false, None, false, false), (false, false));
        assert_eq!(focus(false, true, None, false, false), (false, false));
        assert_eq!(focus(false, true, Some(false), false, false), (true, false));
        assert_eq!(focus(true, false, None, false, true), (true, true));
    }
}
