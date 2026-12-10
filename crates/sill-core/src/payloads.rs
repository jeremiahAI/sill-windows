use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamSource {
    Window {
        #[serde(rename = "_0")]
        id: u32,
    },
    Desktop {},
    None {},
}
impl Default for StreamSource {
    fn default() -> Self {
        Self::None {}
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app_name: String,
    #[serde(rename = "bundleID")]
    pub bundle_id: String,
    pub width: i32,
    pub height: i32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowList {
    pub mac_name: String,
    pub windows: Vec<WindowInfo>,
    pub active: StreamSource,
    pub protocol: u32,
    pub host_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desktop_displays: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desktop_display: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desktop_display_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_console: Option<bool>,
}
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_console_view: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_focus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    pub fps: Option<u32>,
    pub local_cursor: Option<bool>,
}
impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 1280.,
            height: 800.,
            scale: None,
            fps: Some(60),
            local_cursor: Some(true),
        }
    }
}
impl Viewport {
    pub fn valid(&self) -> bool {
        (1. ..=16384.).contains(&self.width)
            && (1. ..=16384.).contains(&self.height)
            && self.scale.is_none_or(|s| (0.25..=4.).contains(&s))
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PointerAction {
    Move,
    LeftDown,
    LeftUp,
    RightDown,
    RightUp,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScrollPhase {
    Began,
    Ended,
    MomentumBegan,
    MomentumEnded,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InputEvent {
    Pointer {
        #[serde(rename = "_0")]
        action: PointerAction,
        x: f64,
        y: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    ScrollGesture {
        #[serde(rename = "_0")]
        phase: ScrollPhase,
        x: f64,
        y: f64,
    },
    Text {
        #[serde(rename = "_0")]
        text: String,
    },
    Key {
        #[serde(rename = "hidUsage")]
        hid_usage: u16,
        down: bool,
        modifiers: u64,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(rename = "maxFPS")]
    pub max_fps: u32,
    pub bitrate: u32,
    pub capture_scale: f64,
    pub prioritize_speed: bool,
    pub virtual_display: bool,
    #[serde(default)]
    pub send_audio: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            max_fps: 60,
            bitrate: 15_000_000,
            capture_scale: 1.,
            prioritize_speed: false,
            virtual_display: false,
            send_audio: false,
        }
    }
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSettings {
    pub token: u64,
    #[serde(rename = "maxFPS")]
    pub max_fps: Option<u32>,
    pub bitrate: Option<u32>,
    pub capture_scale: Option<f64>,
    pub prioritize_speed: Option<bool>,
    pub virtual_display: Option<bool>,
    pub direct_wireless: Option<bool>,
    pub send_audio: Option<bool>,
    pub virtual_desktop: Option<bool>,
    pub virtual_desktop_apps: Option<bool>,
}
impl Settings {
    pub fn valid(&self) -> bool {
        (24..=120).contains(&self.max_fps)
            && (500_000..=150_000_000).contains(&self.bitrate)
            && (0.5..=2.).contains(&self.capture_scale)
    }
    pub fn apply(&mut self, c: &ChangeSettings) {
        if let Some(v) = c.max_fps {
            self.max_fps = v.clamp(24, 120);
        }
        if let Some(v) = c.bitrate {
            self.bitrate = v.clamp(500_000, 150_000_000);
        }
        if let Some(v) = c.capture_scale.filter(|v| (0.5..=2.).contains(v)) {
            self.capture_scale = v;
        }
        if let Some(v) = c.virtual_display {
            self.virtual_display = v;
        }
        if let Some(v) = c.send_audio {
            self.send_audio = v;
        }
        if let Some(v) = c.prioritize_speed {
            self.prioritize_speed = v;
        }
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    pub settings: Settings,
    pub persistent: bool,
    pub virtual_display_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_display_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<RunningStream>,
    pub software_encoder: bool,
    pub session_paired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answering: Option<u64>,
    pub away: Away,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_note: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningStream {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub mbps: u32,
    pub on_virtual_display: bool,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Away {
    pub home_bitrate: u32,
    pub home_capture_scale: f64,
    pub away_bitrate: u32,
    pub away_capture_scale: f64,
    pub this_connection_away: bool,
    pub away_running: bool,
}
impl HostSettings {
    pub fn new(settings: Settings, answering: Option<u64>) -> Self {
        let away = Away {
            home_bitrate: settings.bitrate,
            home_capture_scale: settings.capture_scale,
            away_bitrate: settings.bitrate,
            away_capture_scale: settings.capture_scale,
            this_connection_away: false,
            away_running: false,
        };
        Self {
            os: Some("windows".into()),
            settings,
            persistent: true,
            virtual_display_available: false,
            virtual_display_note: Some("Virtual Display requires the Sill Windows service and driver. Run sill-windows install as Administrator.".into()),
            stream: None,
            software_encoder: false,
            session_paired: true,
            answering,
            away,
            audio_note: None,
        }
    }
}
#[derive(Debug, Deserialize, Serialize)]
pub struct PairRequest {
    pub v: u32,
    pub method: String,
    pub proof: String,
    pub name: String,
    pub model: Option<String>,
}
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
    #[serde(rename = "macID", skip_serializing_if = "Option::is_none")]
    pub mac_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recognition_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tries_left: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<f64>,
}
impl PairResult {
    pub fn failure(reason: &str) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::default()
        }
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Goodbye {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub reconnect: bool,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientStats {
    pub fps: i32,
    pub frame_age_ms: i32,
    pub rtt_ms: i32,
    pub device: String,
    pub frame_age_max_ms: Option<i32>,
    pub rtt_max_ms: Option<i32>,
    pub audio_behind_ms: Option<i32>,
    pub audio_late: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};
    #[test]
    fn swift_sources() {
        for (v, s) in [
            (
                json!({"window":{"_0":4294967295u32}}),
                StreamSource::Window { id: u32::MAX },
            ),
            (json!({"desktop":{}}), StreamSource::Desktop {}),
            (json!({"none":{}}), StreamSource::None {}),
        ] {
            assert_eq!(from_value::<StreamSource>(v.clone()).unwrap(), s);
            assert_eq!(to_value(s).unwrap(), v);
        }
        assert!(from_value::<StreamSource>(json!({"window":{"_0":4294967296u64}})).is_err());
    }
    #[test]
    fn kotlin_input_shapes() {
        for v in [
            json!({"pointer":{"_0":"leftDown","x":0.5,"y":0.25}}),
            json!({"scroll":{"x":0.5,"y":0.5,"dx":0.01,"dy":-0.02}}),
            json!({"scrollGesture":{"_0":"began","x":0.1,"y":0.2}}),
            json!({"text":{"_0":"hi\n\u{8}"}}),
            json!({"key":{"hidUsage":44,"down":true,"modifiers":1048576}}),
        ] {
            assert_eq!(
                to_value(from_value::<InputEvent>(v.clone()).unwrap()).unwrap(),
                v
            );
        }
    }
    #[test]
    fn required_settings_and_tokens() {
        let mut s = Settings::default();
        let c: ChangeSettings = from_value(
            json!({"token":3,"maxFPS":120,"bitrate":8000000,"captureScale":2,"unknown":1}),
        )
        .unwrap();
        s.apply(&c);
        let v = to_value(HostSettings::new(s, Some(c.token))).unwrap();
        for key in [
            "maxFPS",
            "bitrate",
            "captureScale",
            "prioritizeSpeed",
            "virtualDisplay",
        ] {
            assert!(!v["settings"][key].is_null());
        }
        assert_eq!(v["answering"], 3);
        assert_eq!(v["settings"]["maxFPS"], 120);
        assert_eq!(v["settings"]["bitrate"], 8000000);
        assert_eq!(v["settings"]["captureScale"], 2.);
        assert_eq!(v["settings"]["sendAudio"], false);
    }
    #[test]
    fn kotlin_hello_viewport_unknowns() {
        let h: Hello = from_value(json!({"appVersion":"0.6.2","build":"8","protocol":1,"device":"Pixel Tablet (tangorpro)","audio":["aac-eld"],"offConsoleView":1,"textFocus":1,"future":true})).unwrap();
        assert_eq!(h.text_focus, Some(1));
        assert!(from_value::<Hello>(json!({})).is_ok());
        let mut v: Viewport =
            from_value(json!({"width":1133,"height":744,"fps":60,"localCursor":true})).unwrap();
        assert!(v.valid());
        assert_eq!(v.scale, None);
        v.scale = Some(0.1);
        assert!(!v.valid());
        v.scale = None;
        v.width = f64::NAN;
        assert!(!v.valid());
    }
}

/// Only an explicit, case-sensitive opt-in changes legacy Command aliases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyMode {
    #[default]
    Alias,
    Exact,
}
impl Hello {
    pub fn key_mode(&self) -> KeyMode {
        if self.keys.as_deref() == Some("exact") {
            KeyMode::Exact
        } else {
            KeyMode::Alias
        }
    }
}
#[derive(Debug, Serialize, Deserialize)]
pub struct TextFocus {
    pub editable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
}

/// Kind 14: four big-endian f32 values followed by the RGBA PNG.
#[derive(Debug)]
pub struct CursorShape {
    pub hot_x: f32,
    pub hot_y: f32,
    pub width: f32,
    pub height: f32,
    pub png: Vec<u8>,
}
impl CursorShape {
    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            [self.hot_x, self.hot_y, self.width, self.height]
                .iter()
                .all(|v| v.is_finite())
                && self.width > 0.
                && self.height > 0.,
            "invalid cursor dimensions"
        );
        anyhow::ensure!(
            !self.png.is_empty() && self.png.len() <= (1 << 20) - 16,
            "cursor PNG size"
        );
        let mut bytes = Vec::with_capacity(16 + self.png.len());
        for v in [self.hot_x, self.hot_y, self.width, self.height] {
            bytes.extend(v.to_be_bytes());
        }
        bytes.extend_from_slice(&self.png);
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(bytes.len() > 16, "truncated cursor");
        let f = |i| f32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
        let shape = Self {
            hot_x: f(0),
            hot_y: f(4),
            width: f(8),
            height: f(12),
            png: bytes[16..].to_vec(),
        };
        shape.encode()?;
        Ok(shape)
    }
}
