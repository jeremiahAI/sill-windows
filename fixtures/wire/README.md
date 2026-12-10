# Shared Sill wire fixtures

Each case has `<name>.hex` and `<name>.json`. Hex is the complete message: the
14-byte big-endian header followed by the payload, lowercase, with whitespace
ignored. Every timestamp is **1765300000.5**; keyframe is false in these cases.

JSON metadata contains `kind` (u8), `timestamp` (f64), `keyframe` (bool), and a
one-line `note`. JSON messages use `payload` with the parsed JSON value. Binary
messages use `binary` with decoded fields. Cursor fields are `hotX`, `hotY`,
`width`, `height` (f32), and `png` (lowercase hex bytes of a valid 2x2 RGBA PNG).
The cursor wire payload is four big-endian f32s followed by that PNG.

Check the header bytes exactly (including the declared length against the actual
payload). Compare JSON payloads as parsed values, ignoring key order and
whitespace. Also deserialize each into its Rust payload type and reserialize to
an equal JSON value. Compare binary fields individually and re-encode the binary
payload. Discover every pair automatically; an unpaired file fails validation.

Kind 18's payload is the `info`/`key`/`sig` envelope, all standard padded Base64.
`info` decodes to the inner JSON, including `os: "windows"`; the signature covers
those exact bytes. The public **test-only** P-256 private scalar is `[0x01; 32]`.
The signature uses deterministic ECDSA-SHA256 and DER encoding. Inner JSON is
serialized through `serde_json::Value`, as the host does, so reserializing that
value also verifies. Other encoders must verify the original signed bytes rather
than assuming their own JSON key ordering. No production keys are included.

Cases: `hello-windows-viewer`, `hello-macos-viewer`, `hello-legacy-android`,
`cursor-shape`, `host-settings-windows`, `host-info-windows`, `text-focus`,
`key-cmd-c-down`, `key-cmd-c-up`, `key-lgui-down`, `scroll-wheel`.
Legacy Hello has neither platform nor keys, and must select Alias. Only the
case-sensitive string `keys: "exact"` opts into literal GUI keys.

Regenerate from Rust typed payloads and `wire::Message::write`:

```sh
cargo run -p sill-core --example generate_fixtures
cargo test -p sill-core --test fixtures -- --nocapture
```

The normal host retains Command-to-Ctrl aliases for existing clients. The new
`os` fields are additive: Android's named `org.json.JSONObject.get*`/`opt*`
lookups leave unrequested properties unused ([JSONObject API](https://developer.android.com/reference/org/json/JSONObject)).
The existing parsers enumerate known fields, rather than reject unknown fields:
`Payloads.kt:319–366` (settings), `470–491` (host info), as cited in
`docs/PROTOCOL.md` sections 8.1 and 2.8.
