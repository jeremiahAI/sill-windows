# Sill Wire Protocol Specification (Host Implementation Reference)

This document is a byte-exact specification of the Sill wire protocol as a **host** (e.g., Windows C#/.NET) must speak it to interoperate with the existing, unmodified **Sill Android client**.

> **Source-of-truth rule:** Where the reference macOS host (`Saffsanity/sill`) and the Android client (`aminehmida/sill-android`) differ, this specification defines the behavior required to satisfy the **Android client** and explicitly calls out the difference under **Swift vs. Kotlin differences**.

## Conventions & Citation Shortcuts

- All multi-byte integers and IEEE-754 floating-point values on the wire are **big-endian** (network byte order) unless stated otherwise (`StreamMessage.swift:4`, `Wire.kt:10`).
- **Base64URL** means **canonical unpadded RFC 4648 §5** (`-` and `_`, NO `=`, NO whitespace; non-canonical inputs are rejected by both ends) (`RemoteIdentity.swift:12-29`, `Pairing.kt:22-30`).
- **Standard Base64** means **padded RFC 4648 §4** (`+`, `/`, `=`). Used ONLY in kind 18 (`SignedMacInfo`) and kind 43 (`AudioFormat.cookie`) (`Remote.swift:66,85`, `Payloads.kt:490`, `AudioMessage.kt:113-115`).
- **JSON** payloads are UTF-8 encoded without BOM. Swift's `JSONEncoder` omits `nil` optional keys; `org.json` on Android does the same (`Payloads.kt:6-10`). Swift enums with associated values serialize as `{"caseName":{"_0":unlabeled,"label":labeled}}` and parameterless cases as `{"caseName":{}}` (`Payloads.kt:7-9`).
- **SafeText** cleaning (applied to host/device names, status/goodbye messages): collapses all Unicode whitespace/line/paragraph separators to a single ASCII space `0x20`, strips Unicode `CONTROL`, `FORMAT` (bidi overrides, zero-width chars), `SURROGATE`, `PRIVATE_USE`, and `UNASSIGNED` code points, trims ends, and truncates to the character/code-point limit (`Pairing.kt:207-229`, `ProtocolTest.kt:118-124`).
- Source paths below abbreviate:
  - `SP/` = `Saffsanity/sill/Sources/StreamProtocol/`
  - `SH/` = `Saffsanity/sill/Sources/SillHost/`
  - `AND/` = `aminehmida/sill-android/app/src/main/java/me/saffer/sill/android/`
  - `ANDT/` = `aminehmida/sill-android/app/src/test/java/me/saffer/sill/android/`

---

## 1. Transport, TLS, Identity & Discovery

### 1.1 Ports & Addressing
- **Transport:** TCP only (`RemoteTLS.swift:93-103`, `Identity.kt:97-115`).
- **Default remote port:** TCP **7455** (`SH/HostConfig.swift:280`, `AND/client/SillClient.kt:228`, `AND/protocol/Payloads.kt:479`). Valid configurable remote port range on Mac host: `1024..65535` (or `0` for ephemeral; `SH/HostConfig.swift:293`); Android accepts `1..65535` (`AND/net/SavedMacs.kt:169,176`, `AND/crypto/Pairing.kt:182`).
- **Home (Bonjour) port:** Ephemeral TCP port (`0`), advertised via mDNS SRV record (`SH/StreamServer.swift:481`, `AND/net/HomeDiscovery.kt:248`). A Windows host may serve both LAN and remote/Tailscale clients on the same TCP listener (port 7455).
- **Android address parsing (`Endpoint.parse`):** Accepts `host` (defaults to `7455` or link port), `host:port`, `[ipv6]:port`, or bare IPv6 (with `> 1` colons, defaults to `7455`). Rejects strings starting with `sill://`, containing whitespace, or containing `/` (`AND/net/SavedMacs.kt:160-179`).

### 1.2 TCP Socket Options & Timeouts
| Parameter | Android Client | Mac Host | Source |
|---|---|---|---|
| `TCP_NODELAY` | `true` | `true` | `AND/crypto/Identity.kt:99`, `SP/RemoteTLS.swift:95` |
| `SO_KEEPALIVE` | `true` | `true` (idle 5 s, interval 2 s, count 3) | `AND/crypto/Identity.kt:100`, `SP/RemoteTLS.swift:96-99` |
| DSCP / Traffic Class | `0x88` (AF41, interactive video) | `.interactiveVideo` | `AND/crypto/Identity.kt:101`, `SP/RemoteTLS.swift:119` |
| TCP unacked drop time | OS default | 15 s (remote door only) | `SP/RemoteTLS.swift:100` |
| Dial timeout per endpoint | 10,000 ms (TCP connect + TLS handshake) | — | `AND/crypto/Identity.kt:92,108,124`, `SP/RemoteTLS.swift:40` |
| Multi-endpoint dial race | Starts endpoints 1,000 ms apart (or immediately on failure); 20,000 ms overall cap; first TLS handshake wins | — | `AND/net/Pairer.kt:177-234` |

### 1.3 TLS 1.3, ALPN, SNI & Cipher/Curve Constraints
- **TLS Version:** **TLS 1.3 ONLY** (`min = TLSv1.3`, `max = TLSv1.3`). TLS 1.2 and earlier are refused (`AND/crypto/Identity.kt:116,120`, `SP/RemoteTLS.swift:57-58`).
- **Session Resumption / Tickets:** **Disabled.** Mac explicitly disables TLS tickets and resumption so revoked client keys cannot reconnect on a ticket (`SP/RemoteTLS.swift:60-61`). Android creates a fresh `SSLContext` per dial (`AND/crypto/Identity.kt:116`). A Windows host MUST disable TLS session resumption (or re-verify the client certificate SPKI fingerprint on every connection).
- **ALPN:**
  - Session connection: `"sill/1"` (`AND/crypto/Identity.kt:89`, `SP/RemoteTLS.swift:26`).
  - Pairing connection: `"sill-pair/1"` (`AND/crypto/Identity.kt:90`, `SP/RemoteTLS.swift:28`).
  - The host **MUST** advertise both `["sill/1", "sill-pair/1"]` in ALPN (`SP/RemoteTLS.swift:35,65`).
  - The client offers exactly one ALPN and **strictly checks** `socket.applicationProtocol == alpn` after `startHandshake()`; a mismatch or empty negotiated ALPN closes the connection with `NOT_SILL` (`AND/crypto/Identity.kt:121,131-134`).
- **SNI:** The client **always** sends TLS SNI `"sill"` so hostnames/MagicDNS names never cross the wire in cleartext (`AND/crypto/Identity.kt:91,118,122`, `SP/RemoteTLS.swift:38,68`). The host ignores SNI.
- **Cipher Suites & Curves:** Neither Swift (`SP/RemoteTLS.swift`) nor Kotlin (`AND/crypto/Identity.kt`) pins a specific TLS 1.3 cipher suite (standard TLS 1.3 suites such as `TLS_AES_256_GCM_SHA384` `0x1302` / `TLS_AES_128_GCM_SHA256` `0x1301` negotiate normally; Mac measured `0x1302`, `SP/RemoteTLS.swift:19`).
- **Certificate Key Algorithm Constraint (CRITICAL):** Both the host certificate and client certificate **MUST use an EC P-256 (`secp256r1` / `prime256v1`, 256-bit) public key**. Any other key type (RSA, Ed25519, P-384, P-521) causes `Spki.fingerprint()` to return `null` and immediately aborts the handshake (`AND/crypto/Identity.kt:154`, `AND/crypto/Pairing.kt:43-58`, `SP/RemoteIdentity.swift:46-54`).

### 1.4 Certificates, Host Pinning & Mutual TLS Client Recognition
- **Certificate Shape:** Self-signed X.509 v3 certificate signed with the host's persistent P-256 private key using `ecdsa-with-SHA256` (OID `1.2.840.10045.4.3.2`) (`SP/RemoteIdentity.swift:93-122`, `AND/crypto/Identity.kt:55-70`).
  - Mac generates: X.509 v3, no extensions, 16-byte positive random serial (top bit cleared, LSB set), `Issuer = Subject = CN=<16 lowercase hex chars>`, `NotBefore = 2026-01-01T00:00:00Z`, `NotAfter = 9999-12-31T23:59:59Z` (`SP/RemoteIdentity.swift:99-122`).
  - Android generates (in `AndroidKeyStore`, alias `"sill.device.identity"`): `CN=<16 hex>`, 127-bit odd serial, `NotBefore = 2026-01-01`, `NotAfter = 2100-01-01`, `secp256r1`, digests `NONE` + `SHA256` (`AND/crypto/Identity.kt:33,55-70`).
  - **Validation:** Neither side evaluates CA chains, CN, SAN, key usage, extensions, or expiry dates (`AND/crypto/Identity.kt:148-168`, `SP/RemoteTLS.swift:70-79`). *Windows SChannel note:* SChannel still expects a valid date range (`NotBefore <= now <= NotAfter`) on the server's own certificate; keep dates valid and do NOT fail `RemoteCertificateValidationCallback` on self-signed/untrusted chain errors — authenticate solely by SPKI fingerprint.
- **Host Pinning (`SPKI.fingerprint`):**
  1. Extract the leaf certificate's P-256 public key as a **65-byte uncompressed X9.63 point**: `0x04 || X(32 bytes big-endian, zero-padded) || Y(32 bytes big-endian, zero-padded)` (`AND/crypto/Pairing.kt:43-58`, `SP/RemoteIdentity.swift:51`).
  2. Construct the **91-byte DER SubjectPublicKeyInfo (SPKI)** by prepending the fixed 26-byte ASN.1 header (`SEQUENCE { SEQUENCE { OID 1.2.840.10045.2.1 (ecPublicKey), OID 1.2.840.10045.3.1.7 (prime256v1) }, BIT STRING (0x00 || 65-byte point) }`):
     ```
     30 59 30 13 06 07 2a 86 48 ce 3d 02 01 06 08 2a
     86 48 ce 3d 03 01 07 03 42 00 || 04 || X(32) || Y(32)
     ```
     (`AND/crypto/Pairing.kt:35-37`, `SP/RemoteIdentity.swift:36-38,190-191`).
  3. Compute `fingerprint = SHA-256(spki_der)` (**32 bytes**; **43 chars** as canonical unpadded Base64URL) (`AND/crypto/Pairing.kt:40`, `SP/RemoteIdentity.swift:41-43`).
  4. When dialing a saved host (or a `sill://pair` link), Android checks `MessageDigest.isEqual(pin, fp)` inside `X509ExtendedTrustManager.checkServerTrusted` **before** sending its client certificate (`AND/crypto/Identity.kt:152-160`).
- **Client Certificates & Paired Device Recognition (mTLS):**
  - The host **MUST request a client certificate** during the TLS handshake (`sec_protocol_options_set_peer_authentication_required(sp, true)`, `SP/RemoteTLS.swift:64`; in .NET `SslServerAuthenticationOptions.ClientCertificateRequired = true`).
  - Android's `IdentityKeys` **always** presents its single persistent `AndroidKeyStore` P-256 certificate regardless of the `CertificateRequest` issuer list (`AND/crypto/Identity.kt:172-181`).
  - How the host recognizes a paired device: extract the peer's leaf certificate from the TLS handshake, compute its 32-byte P-256 SPKI SHA-256 `fp_device`, and compare against the host's persisted trust list of paired device fingerprints (`SP/RemoteTLS.swift:78`, `SH/DeviceSettings.swift:145-148`, `SH/RemoteAccess.swift:955-969`).
    - On ALPN `"sill/1"` (remote door, or home door with pairing required): reject inside the TLS verify callback if `fp_device` is `nil` or not in the paired trust list (`SP/RemoteTLS.swift:20-21,78`).
    - On ALPN `"sill-pair/1"`: accept any valid P-256 client certificate (`fp_device != nil`) during TLS handshake so kind 19 can be read and verified cryptographically against `fp_device` (`SH/Door.swift:402-437`).

### 1.5 `macID`, `recognitionKey`, and `RecognitionTag`
- **`macID` (`MacId.make`):** Crockford Base32 encoding of the **first 10 bytes (80 bits, MSB first)** of the host's 32-byte SPKI `fingerprint` → **16 uppercase ASCII characters** (`SP/RemoteIdentity.swift:65-88`, `AND/crypto/Pairing.kt:73-89`).
  - Alphabet (32 chars, no `I`, `L`, `O`, `U`): `"0123456789ABCDEFGHJKMNPQRSTVWXYZ"`.
  - Pack each byte into an accumulator MSB-first, emitting 5-bit indices from the top.
  - **Verified test vectors** (`ANDT/ProtocolTest.kt:68-73`):
    - `SHA-256("example")` (`50d858e0985ecc7f6041...`) → `"A3C5HR4RBV67YR21"`
    - `0x00 * 32` → `"0000000000000000"`
    - `0xFF * 32` → `"ZZZZZZZZZZZZZZZZ"`
- **`recognitionKey`:** 32 cryptographically random bytes generated once per host installation and persisted alongside the host's P-256 key (`SH/HostIdentity.swift:61-67`). Sent **only** in `PairResult.recognitionKey` (kind 20) as a 43-character canonical unpadded Base64URL string (`SP/Remote.swift:157-159`, `AND/net/Pairer.kt:145`).
- **`RecognitionTag` (Bonjour TXT key `r`):** 16-character canonical unpadded Base64URL encoding of **12 bytes**:
  ```
  nonce = 6 random bytes (fresh per mDNS registration)
  tag6  = HMAC-SHA256(key = recognitionKey, message = "sill-tag-v1" || nonce)[0..5]
  r     = Base64URL_unpadded(nonce || tag6)   // 12 bytes -> 16 chars
  ```
  (`SP/Pairing.swift:143-176`, `AND/crypto/Pairing.kt:144-152`).
  - **Verified test vector** (`ANDT/ProtocolTest.kt:75-82`): `recognitionKey = 0x11 * 32` matches `r = "oaKjpKWmL4V47Ctm"`.

### 1.6 Bonjour / mDNS Discovery
- **Service type:** `_sill._tcp` (`AND/net/HomeDiscovery.kt:255`, `SH/StreamServer.swift:456`).
- **TXT keys:**
  - `p` (door mode, UTF-8 string):
    - Absent: `PLAIN` (legacy unencrypted TCP). **Android REFUSES to connect** and shows `"<name> runs an older Sill. Update Sill on macOS to connect."` (`AND/client/SillClient.kt:284`).
    - `"0"`: `OPEN` (TLS 1.3, any client key accepted; Android connects without saving/pinning initially, then pins the key for auto-reconnect) (`AND/net/HomeDiscovery.kt:239`, `AND/client/SillClient.kt:285,322-329,370`).
    - `"1"` or any other value (including empty / boolean attribute): `PAIRING_REQUIRED` (TLS 1.3, paired keys only; tapping sends kind 19 `"ask"`) (`AND/net/HomeDiscovery.kt:240`, `SP/Pairing.swift:185-218`, `AND/client/SillClient.kt:286-299`).
  - `r`: 16-character Base64URL `RecognitionTag` (`AND/net/HomeDiscovery.kt:242`, `SP/Pairing.swift:145`). Used by Android to match a discovered LAN host to a `SavedMac` (`AND/client/SillClient.kt:270-275`).
  - `os` (optional, since 2026-12): the host's OS, `"macos"` or `"windows"` (lowercase, the values of HOST_SETTINGS `os`). Viewers use it for a nearby host's icon before connecting; older devices skip it, and a missing `os` means a host older than the key, which was always a Mac. The Windows host sends `os=windows`.
- **Swift vs. Kotlin differences:**
  1. Swift host CLI supports plain TCP (`p` absent); Android **never** speaks plain TCP (`AND/client/SillClient.kt:284`). Always advertise `p=1` (or `p=0`) if using mDNS.
  2. Swift notes RFC 6763 case-insensitivity for TXT keys (`SP/Pairing.swift:201-206`); Android checks `attrs["p"] ?: attrs["P"]` (`AND/net/HomeDiscovery.kt:236`) but checks **lowercase `attrs["r"]` only** (`AND/net/HomeDiscovery.kt:242`). Always emit lowercase `p` and `r`.

### 1.7 Pairing & Connecting Without Bonjour (Direct Address / Tailscale IP)
Bonjour is **completely optional**. When Bonjour is absent (e.g., over Tailscale `100.x.y.z`, MagicDNS `*.ts.net`, Tailscale IPv6 `fd7a:115c:a1e0::/48`, or LAN IP typed directly), a host MUST implement:
1. A persistent P-256 private key + self-signed X.509 v3 certificate (so its SPKI fingerprint and `macID` stay stable across restarts).
2. A TCP listener on port **7455** (or user-configured port) speaking **TLS 1.3** with ALPN `["sill/1", "sill-pair/1"]` and requiring a P-256 client certificate (`ClientCertificateRequired = true`).
3. **For 12-digit code pairing (`Pairer.byCode`):**
   - Host opens a pairing window: generates a valid 12-digit Damm-checked code, precomputes `K = PBKDF2-HMAC-SHA256(code, "sill-pair-v1" || fp_mac, 600_000, 32)`, displays its Tailscale/LAN address (`ip` or `ip:port` if non-7455) and code to the user (`SH/PairingWindow.swift:91-111`, `AND/client/SillClient.kt:227-236`).
   - User types address + 12-digit code in Android. Android dials TCP `<host>:<port>` (default 7455) with ALPN `sill-pair/1`, `pin = null`, computes `proof_D`, sends kind 19 (`method = "code"`), verifies `proof_M` and `macID` in kind 20, saves `SavedMac` with `typedAddresses = ["<host>:<port>"]` and `remotePort = port`, and immediately opens a `sill/1` session (`AND/net/Pairer.kt:37-47,136-155`, `AND/client/SillClient.kt:256-259`).
4. **For link/QR pairing (`Pairer.byLink`):**
   - Host generates a 16-byte random `secret` and builds `sill://pair?v=1&m=<macID>&k=<b64url(fp_mac)>&s=<b64url(secret)>&n=<name>&p=<port>&a=<tailscale-ip>` (up to 5 `a=` parameters; **at least one `a=` is required** unless the user also types an extra address, otherwise Android rejects the link with `"The pairing link names no address."` `AND/net/Pairer.kt:94`).
   - Android dials `link.addresses` via `Dialer.dial` with ALPN `sill-pair/1` **pinned** to `k`, sends kind 19 (`method = "qr"`), verifies `proof_M` and `macID`, saves all keepable addresses + `remotePort = link.port`, and connects (`AND/net/Pairer.kt:89-105,136-155`).
5. **Address filtering (`SavedMacs.keepable`) & dial order (`DialOrder`):**
   - Android strips link-local (`169.254.0.0/16`, `fe80::/10`, any `%` scope) and — in release builds (and always for kind 18 `MacInfo`!) — loopback (`127.0.0.0/8`, `::1`, `localhost`) (`AND/net/SavedMacs.kt:129-149`, `AND/client/SillClient.kt:801`). Tailscale (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`, `*.ts.net`), RFC 1918 LAN, public IPs, and DNS names ARE kept.
   - `DialOrder.endpoints` dials `lastWorked` first, then ranks: loopback (0) → VPN/Tailscale hostname (1) → VPN/Tailscale IP (2) → `lan` (3) → `internet` (4) → other typed (5) (`AND/net/SavedMacs.kt:201-220`).

---

## 2. Pairing End to End

### 2.1 Pairing Connection Flow (`sill-pair/1`)
1. Client connects over TCP + TLS 1.3 with ALPN `"sill-pair/1"` and presents its P-256 client certificate (`AND/net/Pairer.kt:39,62,96`).
2. Client sends **one** framed message of **kind 19** (`PAIR_REQUEST`), payload size `1..4096` bytes (`SH/Door.swift:406-411`). Mac enforces a 4 s deadline after TLS ready (10 s total from connect; `SH/Door.swift:393`, `SH/DoorPolicy.swift:260-285`).
3. Client sets `soTimeout = 15_000 ms` and reads **one** framed message of **kind 20** (`PAIR_RESULT`), max payload `4096` bytes (`AND/net/Pairer.kt:70,117-122`, `AND/protocol/Wire.kt:76`).
4. Host sends kind 20 and **closes the TCP/TLS connection** immediately after write completes (Mac also forces cancel after 250 ms; `SH/Door.swift:424-431`).
5. **Never** send kind 23 `HELLO` on `sill-pair/1`, and never enforce version floors (`DeviceGate`) on `sill-pair/1` (`SH/Door.swift:399-401`).

### 2.2 12-Digit Code & Damm Check Digit (`PairingCode`)
- Format: **12 ASCII digits (`'0'..'9'`)** — 11 uniformly random digits + 1 Damm check digit (`SP/Pairing.swift:14-43`, `AND/crypto/Pairing.kt:92-110`).
- Display formatting: 3 groups of 4 separated by spaces, e.g. `"4829 1355 7208"` (`SP/Pairing.swift:62-67`).
- Input normalization on Android: strips `' '`, `'-'`, and U+00A0 (`\u00A0`); rejects non-ASCII digits (e.g., Arabic-Indic numerals) (`AND/crypto/Pairing.kt:103-104`, `ANDT/ProtocolTest.kt:90`).
- **Damm quasigroup table (`table[interim][digit]`):**
  ```
  row 0: [0, 3, 1, 7, 5, 9, 8, 6, 4, 2]
  row 1: [7, 0, 9, 2, 1, 5, 4, 8, 6, 3]
  row 2: [4, 2, 0, 6, 8, 7, 1, 3, 5, 9]
  row 3: [1, 7, 5, 0, 9, 8, 3, 4, 2, 6]
  row 4: [6, 1, 2, 3, 0, 4, 5, 9, 7, 8]
  row 5: [3, 6, 7, 4, 2, 0, 9, 5, 8, 1]
  row 6: [5, 8, 6, 9, 7, 2, 0, 1, 3, 4]
  row 7: [8, 9, 4, 5, 3, 6, 2, 0, 1, 7]
  row 8: [9, 4, 3, 8, 6, 1, 7, 2, 0, 5]
  row 9: [2, 5, 8, 1, 4, 3, 6, 7, 9, 0]
  ```
  (`SP/Pairing.swift:18-23`, `AND/crypto/Pairing.kt:93-98`).
- **Algorithm:** Start `interim = 0`. For each of the 11 digits `d`: `interim = table[interim][d]`. The 12th digit (check digit) is `interim`. Validating all 12 digits yields `interim == 0` (`SP/Pairing.swift:28-30,57`, `AND/crypto/Pairing.kt:105-107`).
- **Generation:** Use rejection sampling on random bytes (`b < 250`, then `b % 10`) to avoid modulo bias (`SP/Pairing.swift:35-43`).
- **Verified vector:** `"482913557208"` is valid; `"482913557209"` and `"482913557280"` fail with `Typo` (`ANDT/ProtocolTest.kt:85-88`).

### 2.3 Pair Link Format (`PairLink`)
```
sill://pair?v=1&m=<macID>&k=<fp_b64url>&s=<secret_b64url>&n=<name>&p=<port>&a=<addr1>&a=<addr2>...
```
(`SP/Pairing.swift:223-306`, `AND/crypto/Pairing.kt:155-189`).
- **Query parameters:**
  - `v`: **Required, single.** Must equal `"1"`.
  - `m`: **Required, single.** 16-char Crockford `macID`. Must strictly equal `MacId.make(decode(k))`.
  - `k`: **Required, single.** 43-char canonical unpadded Base64URL of the host's 32-byte SPKI fingerprint.
  - `s`: **Required, single.** 22-char canonical unpadded Base64URL of a fresh 16-byte random one-time pairing secret.
  - `n`: Optional (first value kept). Host display name, cleaned with SafeText max 64 code points; defaults to `"Mac"` if empty/missing.
  - `p`: **Required, single.** Host port as ASCII decimal digits, length `<= 5`, integer in `1..65535`.
  - `a`: 0 to 5 occurrences (excess beyond 5 dropped on Android; `AND/crypto/Pairing.kt:186`). Address in dial order: IPv4 (`100.101.102.103`), hostname (`pc.tail1234.ts.net`), optional `:port`, or bracketed IPv6 (`[fd7a:115c:a1e0::1234]` or `[fd7a:115c:a1e0::1234]:7455`).
  - Unknown query parameters are ignored (`SP/Pairing.swift:280`, `AND/crypto/Pairing.kt:176-186`).
- **Percent-encoding:** Encode values leaving only RFC 3986 unreserved chars (`A-Za-z0-9-._~`) plus `:` unescaped. **Never use `+` for space** — Android explicitly replaces `+` with `%2B` before `URLDecoder.decode` (`SP/Pairing.swift:274-277`, `AND/crypto/Pairing.kt:168-174`).
- **Verified example** (`ANDT/ProtocolTest.kt:103-109`):
  ```
  sill://pair?v=1&m=9MAGJQ55FET6EQ97&k=TRUJXKV7tGddJ4fdpWDw5VxaoJJ6CCrGSdJ58SYXv4M&s=XAs4dXaCYc9mS0w-czOAmQ&n=Test%20PC%20%282%29&p=47455&a=127.0.0.1&a=100.101.102.103&a=%5Bfd7a:115c:a1e0::1234%5D&a=192.168.1.20
  ```

### 2.4 Proof Computation (`PairingProof`)
Both `fp_mac` (32 bytes, host TLS cert SPKI SHA-256) and `fp_device` (32 bytes, client TLS cert SPKI SHA-256) **MUST** come from the active TLS session, never from JSON (`SP/Pairing.swift:70-72`, `AND/crypto/Pairing.kt:114-116`).

- **Shared key `K`:**
  - `method == "code"`:
    ```
    K = PBKDF2-HMAC-SHA256(
          password   = UTF8(12 ASCII digits, no spaces),
          salt       = UTF8("sill-pair-v1") || fp_mac,   // 12 + 32 = 44 bytes
          iterations = 600_000,
          dkLen      = 32
        )
    ```
    (`SP/Pairing.swift:81-101`, `AND/crypto/Pairing.kt:118-126`).
  - `method == "qr"`:
    ```
    K = secret   // 16 raw bytes from PairLink `s=`
    ```
    (`SP/Pairing.swift:104`, `AND/net/Pairer.kt:104`).
- **Proofs (32 bytes each, serialized as 43-char canonical unpadded Base64URL):**
  ```
  proof_D = HMAC-SHA256(K, UTF8("sill-pair-v1 device") || 0x00 || fp_device || fp_mac)
  proof_M = HMAC-SHA256(K, UTF8("sill-pair-v1 mac")    || 0x00 || fp_mac    || fp_device)
  ```
  Note the **swapped fingerprint order** between `proof_D` (`fp_device || fp_mac`, 19+1+32+32 = 84 bytes) and `proof_M` (`fp_mac || fp_device`, 16+1+32+32 = 81 bytes)! Compare both in **constant time** (`SP/Pairing.swift:106-135`, `AND/crypto/Pairing.kt:128-135`).
- **Verified test vectors** (`ANDT/ProtocolTest.kt:52-66`):
  - `fp_mac = SHA-256("mac") = 348a629f5ceed032c3e8706ec47d9bfafb00fb4250b018dd965435ca50cb836e`
  - `fp_dev = SHA-256("device") = 263a4dbe41488fb87214b0032339dbb9f0c8da14c16dfcf13084bf3c2552eca5`
  - Code `"482913557208"`:
    - `K = e9baf879a1cc4ac8b21554df480b6c1621671319107c91e7cb05d154f649d31d`
    - `proof_D = "dk7PZj4vHsAxj--1u9Vg7ehSn8a1tWc0RCG46YpFVO8"`
    - `proof_M = "6BmGWC9XT8J8OY8phhq9bASgoSnoWpRxBeqZtvRrWmk"`
  - QR `secret = 0x22 * 16`:
    - `proof_D = "AyZAJqNTU5nSKEaHx6RZOf0K5dOeygR_8JSrCV_gNOo"`
    - `proof_M = "XAX-uZPsq_Ax8fvI_sV7Ex0a-ROi19rI-FW-ykPh9TE"`

### 2.5 Kind 19 `PairRequest` (Device → Host)
```json
{"v":1,"method":"code","proof":"dk7PZj4vHsAxj--1u9Vg7ehSn8a1tWc0RCG46YpFVO8","name":"Pixel Tablet","model":"tangorpro"}
```
| Field | Type | Required | Notes | Source |
|---|---|---|---|---|
| `v` | `Int` | Yes | Must be `1`. Host MUST answer any `v != 1` with `{"ok":false,"reason":"closed"}` without counting a try. | `SP/Remote.swift:115,145`, `SH/Door.swift:432-434` |
| `method` | `String` | Yes | `"code"`, `"qr"`, `"ask"` (Bonjour home door only), or `"cancel"` (home door only). On remote door, `"ask"` and `"cancel"` MUST return `reason: "closed"` without counting a try. | `SP/Remote.swift:116-143`, `AND/protocol/Payloads.kt:152-153` |
| `proof` | `String` | Yes | Canonical unpadded Base64URL of 32-byte `proof_D` (`""` for `"ask"` and `"cancel"`). | `SP/Remote.swift:123`, `AND/net/Pairer.kt:68,115` |
| `name` | `String` | Yes | Human device name; host applies SafeText. | `SP/Remote.swift:125`, `AND/protocol/Payloads.kt:153` |
| `model` | `String?` | Optional | Hardware model (Android always sends `Build.MODEL`). | `SP/Remote.swift:127`, `AND/client/SillClient.kt:235` |
| `cable` | `Bool?` | Optional | **Swift vs. Kotlin diff:** Swift defines optional `cable: Bool?` for USB auto-pair (`SP/Remote.swift:131`); Android never sends `cable` (`AND/protocol/Payloads.kt:152-153`). |

### 2.6 Kind 20 `PairResult` (Host → Device)
Success example:
```json
{"ok":true,"proof":"6BmGWC9XT8J8OY8phhq9bASgoSnoWpRxBeqZtvRrWmk","macID":"9MAGJQ55FET6EQ97","name":"Work PC","recognitionKey":"ERERERERERERERERERERERERERERERERERERERERERE"}
```
Failure example:
```json
{"ok":false,"reason":"code","triesLeft":4}
```
| Field | Type | When sent | Notes | Source |
|---|---|---|---|---|
| `ok` | `Bool` | Always | `true` on pairing accepted, `false` otherwise. | `SP/Remote.swift:150`, `AND/protocol/Payloads.kt:455` |
| `proof` | `String?` | `ok: true` | **Required for Android.** Canonical unpadded Base64URL of `proof_M`. Android rejects `ok: true` if missing or invalid! | `AND/net/Pairer.kt:125-128`, `SP/Remote.swift:152` |
| `macID` | `String?` | `ok: true` | **Required for Android.** Must equal `MacId.make(fp_mac)`; Android refuses to save on mismatch. | `AND/net/Pairer.kt:129-130`, `SP/Remote.swift:154` |
| `name` | `String?` | `ok: true` | Host display name (Android SafeText max 64, fallback `"Mac"`). | `AND/net/Pairer.kt:144`, `SP/Remote.swift:156` |
| `recognitionKey` | `String?` | `ok: true` | 43-char canonical unpadded Base64URL of 32-byte `recognitionKey` (may be omitted if host never advertises Bonjour; Android stores `null`). | `AND/net/Pairer.kt:145`, `SP/Remote.swift:159` |
| `reason` | `String?` | `ok: false` | Known values: `"code"`, `"closed"`, `"expired"`, `"stopped"`, `"busy"`, `"shown"`, `"openOnMac"`, `"locked"`. | `SP/Remote.swift:160-163,188-196`, `AND/net/Pairer.kt:74-81,164-173` |
| `triesLeft` | `Int?` | `reason == "code"` | Remaining attempts before window closes (`5 - failures`). | `SP/Remote.swift:165`, `AND/net/Pairer.kt:165` |
| `retryAfter` | `Double?` | `reason == "busy"` | Seconds until next attempt accepted (Android displays `max(1, retryAfter.toInt())`). | `SP/Remote.swift:167`, `AND/net/Pairer.kt:169` |
| `method` | `String?` | Swift USB only | **Swift vs. Kotlin diff:** Swift uses `"cable"` for proof-less USB auto-pair (`SP/Remote.swift:172`); Android never accepts `ok: true` without a valid `proof` (`AND/net/Pairer.kt:125-128`). |
| `message` | `String?` | Unknown `reason` | Custom SafeText message (max 300 chars) displayed by Android when `reason` is not in the known set. | `SP/Remote.swift:178,201-205`, `AND/net/Pairer.kt:80,172` |

- **Swift vs. Kotlin diff (validation):** In `Pairer.exchange` (`code`/`qr`), Android strictly requires `msg.kind == 20 && msg.payload.size <= 4096` (`AND/net/Pairer.kt:120`). In `Pairer.ask` (`ask`/`cancel`), Android parses `msg.payload` without checking `msg.kind` or `<= 4096` (`AND/net/Pairer.kt:71-73`). Always send kind 20 `<= 4096` bytes.

### 2.7 Pairing Rate Limits & Window Semantics
Reference host rules (`SH/PairingWindow.swift:77-82,137-169`, `SH/DoorPolicy.swift:191-310`):
- **Window lifetime:** `300 s` (5 minutes). Single-use: closes immediately on first valid proof (`reason: "closed"` for subsequent attempts).
- **Wrong-proof cap:** `maxFailures = 5`. Failures 1–4 return `reason: "code"` with `triesLeft = 5 - failures` and impose global backoff of `[1, 2, 4, 8]` seconds (`reason: "busy"`, `retryAfter`). Failure 5 closes the window and returns `reason: "stopped"` (subsequent attempts return `"closed"`).
- **Per-source spacing:** `5 s` between attempts from the same source IP (`reason: "busy"`, `retryAfter`).
- **Key derivation not ready:** If PBKDF2 `codeKey` hasn't finished computing yet, return `reason: "busy"`, `retryAfter: 1` without counting a failure (`SH/PairingWindow.swift:150-152`).
- **Connection admission (DoS protection in Mac host):** 8 shared + 2 reserved pending slots, max 2 concurrent pending per source/IPv6 `/64`, 4 s handshake deadline (10 s for known address), 4 s `requestDeadline` for kind 19 (10 s total `admissionDeadline`), 5 failures in 60 s → 300 s IP backoff (`SH/DoorPolicy.swift:260-310`).

### 2.8 Kind 18 `SignedMacInfo` & `MacInfo` (Host → Device, on Session)
Sent on `sill/1` sessions right after kind 16 (`HOST_SETTINGS`) and whenever host addresses/name/port/remoteAccess change (`SH/StreamCoordinator.swift:5674`, `SH/RemoteAccess.swift:1010-1023`).

- **Envelope (`SignedMacInfo`):**
  ```json
  {
    "info": "<STANDARD Base64 of exact UTF-8 JSON bytes of MacInfo>",
    "key":  "<STANDARD Base64 of 65-byte uncompressed X9.63 P-256 public key (04||X||Y)>",
    "sig":  "<STANDARD Base64 of ASN.1 DER ECDSA-P256-SHA256 signature over raw info bytes>"
  }
  ```
  > **CRITICAL:** All three fields use **STANDARD padded Base64** (`+`, `/`, `=`), **NOT** Base64URL (`SP/Remote.swift:66,85`, `AND/protocol/Payloads.kt:490-491`).
  > **CRITICAL (C#/.NET):** .NET's `ECDsa.SignData(bytes, HashAlgorithmName.SHA256)` defaults to IEEE P1363 (`r || s`, 64 bytes)! You **MUST** pass `DSASignatureFormat.Rfc3279DerSequence` so `sig` is ASN.1 DER (`SHA256withECDSA` on Android `AND/crypto/Pairing.kt:196`, `ecdsaSignatureMessageX962SHA256` on Mac `SP/Remote.swift:83`).

- **Inner `MacInfo` JSON** (signed over its exact raw UTF-8 bytes before Base64 encoding):
  ```json
  {
    "v": 1,
    "macID": "9MAGJQ55FET6EQ97",
    "name": "Work PC",
    "issuedAt": 1765140000.123,
    "remoteAccess": true,
    "remotePort": 7455,
    "internet": false,
    "addresses": [
      {"host": "work-pc.tail1234.ts.net", "kind": "vpn", "via": "Tailscale"},
      {"host": "100.101.102.103", "kind": "vpn", "via": "Tailscale"},
      {"host": "192.168.1.20", "port": 7455, "kind": "lan", "via": "Ethernet"}
    ]
  }
  ```
  | Field | Type | Notes | Source |
  |---|---|---|---|
  | `v` | `Int` | `1`. **Swift vs. Kotlin diff:** Swift always emits `v: 1` (`SP/Remote.swift:41`); Android ignores `v` (`AND/protocol/Payloads.kt:470-481`). Emit `1` for compatibility. |
  | `macID` | `String` | Required. 16-char Crockford `MacId.make(fp_mac)`. | `SP/Remote.swift:43`, `AND/protocol/Payloads.kt:478` |
  | `name` | `String` | Host name (SafeText max 64, default `"Mac"`). | `SP/Remote.swift:45`, `AND/client/SillClient.kt:804` |
  | `issuedAt` | `Double` | Unix epoch seconds. Android **ignores** the update unless `issuedAt > savedMac.infoIssuedAt`! | `SP/Remote.swift:47`, `AND/client/SillClient.kt:799` |
  | `remoteAccess` | `Bool` | Must be `true` for Android to replace `savedMac.addresses` with `addresses`. | `SP/Remote.swift:49`, `AND/client/SillClient.kt:806` |
  | `remotePort` | `Int` | `1..65535` (default `7455`). | `SP/Remote.swift:51`, `AND/client/SillClient.kt:805` |
  | `internet` | `Bool` | Informational flag. | `SP/Remote.swift:53`, `AND/protocol/Payloads.kt:479` |
  | `addresses` | `[MacAddress]` | Objects `{"host":String, "port":Int?, "kind":"vpn"|"lan"|"internet", "via":String}` (IPv6 without brackets). Android filters with `keepable(host, allowLoopback=false)`. | `SP/Remote.swift:18-35`, `AND/client/SillClient.kt:801,806` |
- **Android verification sequence (`SillClient.macInfo`):** Verifies ECDSA-SHA256 signature over raw `info` bytes → checks `Spki.fingerprint(key) == session.conn.macFingerprint` → parses `MacInfo` → checks `info.macID == MacId.make(fp)` → looks up `SavedMac` by `macID` → checks `savedMac.fingerprint == fp` and `info.issuedAt > savedMac.infoIssuedAt` → updates `name`, `remotePort`, `addresses` (if `remoteAccess && usable.isNotEmpty()`), and `infoIssuedAt` (`AND/client/SillClient.kt:793-812`).

---

### P0 desktop capability extensions

Hello (kind 23) optionally carries `platform` (`macos`, `windows`, `android`,
`ios`) and `keys`. Only `keys: "exact"` selects literal GUI keys on the Windows
host: HID `0xE3`/`0xE7` inject `VK_LWIN`/`VK_RWIN`, and modifier bit 20 injects
Win. Missing or any other `keys` value retains the Command-to-Ctrl alias.
`platform` is informational and does not choose the key mode.

Windows HOST_SETTINGS (kind 16) includes top-level `"os":"windows"`. Kind 18
includes that field in the **inner signed MacInfo bytes**, with the envelope
unchanged. Android's `HostSettingsState.parse` (`Payloads.kt:319–366`) and
`MacInfo.parse` (`Payloads.kt:470–481`) request named fields using
`org.json.JSONObject.get*`/`opt*`; they leave unknown keys unused, so `os` is
backward compatible ([JSONObject API](https://developer.android.com/reference/org/json/JSONObject)).
The signature still covers the original decoded `info` bytes; unknown fields
must be retained by any verifier that reserializes. The Rust host serializes
through `serde_json::Value` before signing; the golden corpus checks a parse and
reserialization of that value also verifies. Reordering keys with a different
encoder is not a general substitute for verifying the original signed bytes.

## 3. Session Framing, Startup Order, Liveness & Goodbye

### 3.1 Wire Framing (14-Byte Big-Endian Header)
Every message on both `sill/1` and `sill-pair/1` uses the exact same 14-byte header followed by `payloadLength` bytes (`SP/StreamMessage.swift:4,113,139-158`, `AND/protocol/Wire.kt:10,67,81-89,107-122`):

| Offset | Size | Type | Endianness | Field | Meaning |
|---|---|---|---|---|---|
| `0` | 1 | `UInt8` | — | `kind` | Message kind (`0..255`). |
| `1` | 8 | `Float64` (`Double`) | Big-Endian | `timestamp` | IEEE-754 double: Unix epoch seconds (`1970-01-01T00:00:00Z`). |
| `9` | 1 | `UInt8` | — | `isKeyframe` | `1` = true, `0` = false (readers test `byte == 1`). |
| `10` | 4 | `UInt32` | Big-Endian | `payloadLength` | Byte length of following payload (`0..cap`). |
| `14` | `payloadLength` | `Byte[]` | — | `payload` | Kind-specific binary or UTF-8 JSON bytes. |

### 3.2 Payload Size Caps & Unknown Kinds
| Direction / Scope | Max `payloadLength` | Violation Behavior | Source |
|---|---|---|---|
| Device → Host (session) | `1,048,576` B (`1 MiB`) | Close connection immediately | `SP/StreamMessage.swift:119`, `AND/protocol/Wire.kt:70` |
| Pairing (`sill-pair/1`, kinds 19 & 20) | `4,096` B (`4 KiB`; host also requires `> 0` for kind 19) | Close connection / fail pairing | `SP/StreamMessage.swift:121`, `SH/Door.swift:407`, `AND/net/Pairer.kt:120` |
| Host → Device `FRAME` (kind 1) | `33,554,432` B (`32 MiB`) | Client throws `IOException` and ends session | `SP/StreamMessage.swift:123`, `AND/protocol/Wire.kt:72,113-114` |
| Host → Device any other kind | `4,194,304` B (`4 MiB`) | Client throws `IOException` and ends session | `SP/StreamMessage.swift:125`, `AND/protocol/Wire.kt:74,113-114` |

- **Unknown kinds:** Both peers MUST read and discard `payloadLength` bytes (subject to the cap) and continue reading the stream without closing (`SP/StreamMessage.swift:151-153`, `AND/client/SillClient.kt:586-698`).

### 3.3 Exact Session Startup Message Order
1. **TLS 1.3 handshake** completes on ALPN `"sill/1"` (mutual TLS; host verifies paired `fp_device` unless home open door).
2. **Client immediately queues kind 23 `HELLO`** as the very first message on the socket (`AND/net/Session.kt:74-75`), starts the 250 ms `PING` timer (`AND/net/Session.kt:77`), starts the 1 s `CLIENT_STATS` timer (`AND/net/Session.kt:78`), and arms a **10,000 ms timer** waiting for the first kind 2 `WINDOW_LIST` (`AND/client/SillClient.kt:398-401`).
   - Android `HELLO` JSON (`AND/protocol/Payloads.kt:107-116`, `AND/client/SillClient.kt:384-388`):
     ```json
     {
       "appVersion": "0.6.2",
       "build": "8",
       "protocol": 1,
       "device": "Pixel Tablet (tangorpro)",
       "audio": ["aac-eld"],
       "offConsoleView": 1,
       "textFocus": 1
     }
     ```
     - Every field is optional (`{}` decodes; older clients may send no `HELLO` at all — `SP/Compatibility.swift:8-9,102-122`).
     - **Swift vs. Kotlin diff:** `textFocus: 1` is sent by Android (`AND/protocol/Payloads.kt:114`, `AND/client/SillClient.kt:387`) but does not exist in the Swift `Hello` struct checked (`SP/Compatibility.swift:104-128`). Host decoders must ignore unknown keys in `HELLO`.
3. **Host admission / incompatibility check (`DeviceGate`):**
   - If refusing the device (e.g., version below minimum, server busy/full, or revoked), send **kind 22 `GOODBYE`** (nothing before it!) and close the connection (`SP/Compatibility.swift:12`, `SH/Door.swift:375-391`).
4. **Host sends initial catalog immediately on connect** (`SH/StreamCoordinator.swift:5651-5691`):
   1. **Kind 2 `WINDOW_LIST`** — **MANDATORY within 10 s** or Android disconnects with `"no window list in 10 s"` (`AND/client/SillClient.kt:399-401`).
   2. **Kind 16 `HOST_SETTINGS`** — enables the Settings UI on Android (`AND/client/SillClient.kt:781`).
   3. **Kind 18 `MAC_INFO`** — updates saved host name/port/addresses (`SH/StreamCoordinator.swift:5674`).
   4. **Kind 4 `APP_ICON`** — one message per cached icon (`SH/StreamCoordinator.swift:5680-5683`).
   5. **Kind 5 `APP_LIST`** — installed apps array (`SH/StreamCoordinator.swift:5684-5685`).
   6. **Kind 14 `CURSOR_SHAPE`** — current cursor image, if available (`SH/StreamCoordinator.swift:5688-5690`).
   7. If a source is already streaming, host requests a keyframe (`SH/StreamCoordinator.swift:777`) and sends kind 0 `PARAMETER_SETS` + kind 1 `FRAME` (`isKeyframe = 1`).
5. **Client reactions on receiving the FIRST kind 2 `WINDOW_LIST`** (`AND/client/SillClient.kt:723-761`):
   - Transitions from `Phase.Connecting` to `Phase.Streaming` and saves `lastWorked` + `lastConnectedAt`.
   - Sends **kind 27 `FETCH_MENU`** subscription: `{"token":1}`.
   - Immediately sends **kind 9 `VIEWPORT`** (if panel dimensions have been measured).
   - If `list.active == {"none":{}}`: immediately sends **kind 6 `SELECT_SOURCE`** `{"desktop":{}}` (throttled to at most once every 10 s; if a previously watched window just disappeared from `windows`, waits `2000 + max(0, rttMaxMs)` ms first; `AND/client/SillClient.kt:740-758`).
   - If `list.clipboard >= 1` and user has Share Clipboard enabled: sends **kind 32 `CLIPBOARD`** `{}` subscription (`AND/client/SillClient.kt:760`).

### 3.4 Liveness, Keepalive & Timeouts
| Mechanism | Timing / Formula | Behavior & Notes | Source |
|---|---|---|---|
| Client `PING` (kind 10) | Every **250 ms** | 8-byte BE `Double` (`SystemClock.elapsedRealtimeNanos() / 1e9`). Host **MUST** echo verbatim as kind 11 `PONG`. | `AND/net/Session.kt:77,196,232` |
| Clipboard receipt `PING` (kind 10) | On user Paste | **16-byte** random nonce. Host **MUST** echo all 16 bytes verbatim as kind 11 `PONG` (do NOT assume `PING` is always 8 bytes!). | `AND/net/Session.kt:176-182`, `AND/clipboard/ClipboardSync.kt:347-348` |
| Client silence timeout | `max(6000 ms, 4 × worstRecentRttMs)` | Checked every 250 ms against `lastReceivedAt`. Updated on every read chunk (up to **256 KiB** pieces inside `MessageReader`), so large slow keyframes count as alive. Exceeding closes session. | `AND/net/Session.kt:171,197-199`, `AND/protocol/Wire.kt:118-140` |
| Client first-catalog timeout | **10,000 ms** | Armed at `session.start()`; closes with `"no window list in 10 s"` if no kind 2 arrives. | `AND/client/SillClient.kt:399-401` |
| Host `TICK` (kind 13) | Every **30 ms** while streaming or within 3 s of input | Empty 0-byte payload (`14` bytes total). Keeps mobile Wi-Fi radio out of power-save sleep. Mac skips sending over TLS if anything else was sent within 30 ms, or over USB cable. Android discards `TICK`, though its bytes refresh `lastReceivedAt`. | `SH/StreamServer.swift:256-299`, `AND/net/Session.kt:183` |
| Host dead-peer eviction (Mac reference) | Remote: **8 s** silence (after 8 s grace) or **15 s** undrained frame (after 15 s grace). Home: **4 s** undrained frame (after 8 s grace). | Closes connection. Note: client sends `PING` every 250 ms and `CLIENT_STATS` every 1 s, so 8 s silence reliably detects dead peers. | `SH/StreamServer.swift:1337-1339,1370,1861-1870` |

### 3.5 Kind 22 `GOODBYE` (Host → Device)
```json
{"reason":"update","message":"Update Sill on this device to connect.","minimumVersion":"1.0","reconnect":false}
```
All optional fields omitted when `nil` (`SP/Remote.swift:208-240`, `AND/protocol/Payloads.kt:435-445`):
- `reason` (`String`, **required**; if unparseable, Android substitutes `""` with `reconnect = false`, `AND/client/SillClient.kt:685`)
- `message` (`String?`, SafeText max 300 chars)
- `minimumVersion` (`String?`)
- `reconnect` (`Bool?`)

**CRITICAL:** On Android, receiving kind 22 **does NOT close the socket** — Android merely stores `this.goodbye` and acts on it when `onEnded` fires (`AND/client/SillClient.kt:628-651,685`). The host **MUST** close the connection immediately after sending kind 22 (Mac flushes and cancels after 250 ms; `SH/Door.swift:390`).

**Android `goodbyePolicy` (`AND/client/SillClient.kt:632,666-676`):**

| `reason` | Side Effect | Auto-Reconnect? | Status Copy Shown |
|---|---|---|---|
| *(none / socket EOF)* | — | **Yes** | *(reconnects)* |
| `"quit"` | — | **Yes** | `"<name> quit Sill."` |
| `"busy"` | — | **Yes** | `"<name> is serving as many devices as it can."` |
| `"removed"` | Marks `SavedMac.revoked = true` | **No** | `"<name> removed this device. Pair it again to connect."` |
| `"pairingRequired"` | — | **No** | `"<name> now asks devices to pair. Pair this device again."` |
| `"remoteOff"` | — | Only if `homeOf(mac) != null` (on LAN) | `"Remote Access is off on <name>."` |
| `"internetOff"` | — | Only if `homeOf(mac) != null` (on LAN) | `"<name> no longer takes connections from the internet."` |
| `"update"`, `"restarting"`, or any other string | — | `g.reconnect == true` | `SafeText.label(g.message, 300)` or `"<name> ended the session."` |

- **Swift vs. Kotlin diff:** Swift defines named constants `"update"` and `"restarting"` (`SP/Remote.swift:235-239`); Android handles both via the generic `else` branch, which honors `message` and `reconnect == true` identically. Always include `message` and explicit `reconnect` (`false` for `"update"`, `true` for `"restarting"`).

---

## 4. Catalog & Source Control (Kinds 2, 3, 4, 5, 6, 7, 15)

### 4.1 `StreamSource` Encoding (Used in Kinds 2 and 6)
Swift `Codable` enum JSON (`SP/Switcher.swift:4-8`, `AND/protocol/Payloads.kt:15-34`, `ANDT/ProtocolTest.kt:189-192`):
- Nothing streaming: `{"none":{}}`
- Desktop / monitor: `{"desktop":{}}`
- Specific window (`id` is unsigned 32-bit `UInt32`): `{"window":{"_0":42}}`

### 4.2 Kind 2 `WINDOW_LIST` (Host → Device)
Sent on connect, whenever the window list changes, whenever `active` changes, or when host capabilities/lock/display state change (`SP/StreamMessage.swift:10`, `SP/Switcher.swift:34-117`, `AND/protocol/Payloads.kt:162-216`).

```json
{
  "macName": "Work PC",
  "windows": [
    {
      "id": 1042,
      "title": "PROTOCOL.md — Visual Studio Code",
      "appName": "Code",
      "bundleID": "com.microsoft.VSCode",
      "width": 1280,
      "height": 800
    }
  ],
  "active": {"window": {"_0": 1042}},
  "launchID": "7f3a9c2e-1b4d-4e5a-9c6b-8d2e1f0a3b4c",
  "hostVersion": "0.6.0",
  "protocol": 1,
  "gestures": 1,
  "clipboard": 1,
  "keyRepeat": 1,
  "desktopDisplays": 2,
  "desktopDisplay": 1,
  "desktopDisplayNames": ["DELL U2723QE", "Built-in"],
  "desktopVirtual": 2
}
```

| Field | Type | Default on Android if omitted | Meaning & Host Rules | Source |
|---|---|---|---|---|
| `macName` | `String` | `"Mac"` | Host display name (Android applies SafeText max 64). | `SP/Switcher.swift:35`, `AND/protocol/Payloads.kt:195`, `AND/client/SillClient.kt:703` |
| `windows` | `[WindowInfo]` | `[]` | Array of `{id: UInt32, title: String, appName: String, bundleID: String, width: Int, height: Int}`. `width`/`height` are logical points (DIPs). Keep order stable (first seen first). Android prunes its thumbnail cache to `windows.map { it.id }`. | `SP/Switcher.swift:10-23,36`, `AND/protocol/Payloads.kt:189-193`, `AND/client/SillClient.kt:715-716` |
| `active` | `StreamSource` | `{"none":{}}` | Currently streaming source. If `{"none":{}}`, Android auto-requests `{"desktop":{}}`! | `SP/Switcher.swift:37`, `AND/protocol/Payloads.kt:197`, `AND/client/SillClient.kt:740-758` |
| `launchID` | `String?` | `null` | Random per-launch identifier (constant for the lifetime of the host process). | `SP/Switcher.swift:43`, `AND/protocol/Payloads.kt:198` |
| `hostVersion` | `String?` | `null` | Host version string (e.g., `"0.6.0"`). | `SP/Switcher.swift:47`, `AND/protocol/Payloads.kt:199` |
| `protocol` | `Int?` | `null` | Wire generation (`1`). | `SP/Switcher.swift:50`, `AND/protocol/Payloads.kt:200` |
| `gestures` | `Int?` | `0` | `1` if host accepts kind 28 `GESTURE`; omit/`null` to prevent Android from sending kind 28. | `SP/Switcher.swift:55`, `AND/client/SillClient.kt:704,1105` |
| `clipboard` | `Int?` | `0` | `1` if host supports kind 32 text clipboard; omit/`null` so Android sends no kind 32. | `SP/Switcher.swift:62`, `AND/client/SillClient.kt:706,760` |
| `keyRepeat` | `Int?` | `0` | `1` if host repeats held `.key` events between `down:true` and `down:false`. When `0`/omitted, Android sends hardware keyboard characters via `.text` instead of `.key`! | `SP/Switcher.swift:70`, `AND/client/SillClient.kt:707` |
| `desktopDisplays` | `Int?` | `null` | Number of desktop display stops (`>= 2`). Omit if only 1 display. Android sends kind 47 `NEXT_DISPLAY` only when `>= 2`. | `SP/Switcher.swift:79`, `AND/client/SillClient.kt:719,931` |
| `desktopDisplay` | `Int?` | `null` | 1-based index of currently selected display stop (`1..desktopDisplays`). | `SP/Switcher.swift:80`, `AND/client/SillClient.kt:720` |
| `desktopDisplayNames` | `[String]?` | `null` | Display names in stop order (only when `desktopDisplays` is set). | `SP/Switcher.swift:84`, `AND/protocol/Payloads.kt:209-211` |
| `desktopVirtual` | `Int?` | `null` | 1-based stop index of Virtual Desktop if present in cycle. | `SP/Switcher.swift:91`, `AND/client/SillClient.kt:722` |
| `locked` | `Bool?` | `null` | `true` when host session is locked or off-console (`windows` must be `[]`, `clipboard` & `desktopDisplays*` omitted). Omit when unlocked. | `SP/Switcher.swift:98`, `SH/LockPolicy.swift:509-522` |
| `offConsole` | `Bool?` | `null` | With `locked: true`: `true` if another user / login screen owns console (Android covers video stream with shade). | `SP/Switcher.swift:102`, `AND/protocol/Policies.kt:96-116` |
| `offConsoleView` | `Bool?` | `null` | With `locked: true, offConsole: true`: `true` if showing view-only desktop/windows to a client whose `HELLO` had `offConsoleView: 1`. | `SP/Switcher.swift:109`, `AND/protocol/Policies.kt:102-116` |

### 4.3 Kind 3 `THUMBNAIL` (Host → Device)
Binary payload (`> 4` bytes; `SP/Switcher.swift:250-260`, `AND/protocol/Blobs.kt:12-16`):

| Offset | Size | Type | Field |
|---|---|---|---|
| `0` | 4 | `UInt32` BE | `windowID` (matches `WindowInfo.id`) |
| `4` | `N` | `Byte[]` | JPEG image bytes (`N >= 1`) |

- Mac captures thumbnails fit inside **208×132 px**, JPEG quality **0.6** (`SH/WindowCatalog.swift:554-571,749-754`).
- Android decodes with `BitmapFactory.decodeByteArray` and caches by `windowID`, dropping entries whose `windowID` disappears from `WINDOW_LIST` (`AND/client/SillClient.kt:598-601,716`).

### 4.4 Kind 4 `APP_ICON` (Host → Device)
Binary payload (`> 2 + bundleIDLength` bytes; `SP/Switcher.swift:262-278`, `AND/protocol/Blobs.kt:18-23`):

| Offset | Size | Type | Field |
|---|---|---|---|
| `0` | 2 | `UInt16` BE | `bundleIDLength` (UTF-8 byte length) |
| `2` | `bundleIDLength` | UTF-8 bytes | `bundleID` (matches `WindowInfo.bundleID` and `AppInfo.bundleID`) |
| `2 + bundleIDLength` | `N` | `Byte[]` | PNG image bytes (`N >= 1`) |

- Mac renders 64×64 RGBA PNGs and sends each `bundleID` once per connection (`SH/WindowCatalog.swift:695,757-767`, `SH/StreamCoordinator.swift:5680-5683`).
- On Windows, use a stable synthetic `bundleID` per application (e.g., executable path hash or `win.<exe-stem>`, matching `WindowInfo.bundleID`).

### 4.5 Kind 5 `APP_LIST` (Host → Device)
UTF-8 JSON array (`SP/Switcher.swift:26-32`, `AND/protocol/Payloads.kt:160,218-224`):
```json
[{"name":"Visual Studio Code","bundleID":"com.microsoft.VSCode"}]
```

### 4.6 Kind 6 `SELECT_SOURCE` (Device → Host)
UTF-8 JSON `StreamSource` (`SP/StreamMessage.swift:15`, `AND/protocol/Payloads.kt:70`, `AND/client/SillClient.kt:939-944`):
- `{"desktop":{}}`
- `{"window":{"_0":1042}}`
- `{"none":{}}`

Host switches capture/encode pipeline to the requested source, broadcasts updated kind 2 `WINDOW_LIST` with the new `active`, and begins streaming kind 0 `PARAMETER_SETS` + kind 1 `FRAME` (`isKeyframe = 1`). Note: Android's `StreamSource.Window.id` is `Long` serialized as JSON integer; `CGWindowID` / Windows `HWND` (if 32-bit) fits in `UInt32` (`0..4294967295`). *Windows note:* On 64-bit Windows, user-mode `HWND` values fit in 32 bits, or map `HWND` to a host-assigned sequential `UInt32` ID so it always fits `UInt32` cleanly!

### 4.7 Kind 7 `LAUNCH_APP` (Device → Host)
UTF-8 JSON (`SP/Switcher.swift:225-228`, `AND/protocol/Payloads.kt:72`, `AND/client/SillClient.kt:946-952`):
```json
{"bundleID":"com.microsoft.VSCode"}
```
Host launches the app and automatically selects its first window (updating `WINDOW_LIST`), unless Virtual Desktop app-opening mode is active.

### 4.8 Kind 15 `WINDOW_COMMAND` (Device → Host)
UTF-8 JSON (`SP/Switcher.swift:231-236`, `AND/protocol/Payloads.kt:74`, `AND/client/SillClient.kt:954-958`):
```json
{"id":1042,"action":"close"}
```
- `id`: `UInt32` window ID.
- `action`: `"close"`, `"minimize"`, or `"fullScreen"`.

---

## 5. Video Pipeline (Kinds 0, 1, 44)

### 5.1 Kind 0 `PARAMETER_SETS` (Host → Device)
Binary payload (`SP/StreamMessage.swift:162-199`, `AND/protocol/Blobs.kt:37-69`):

| Offset | Size | Type | Field |
|---|---|---|---|
| `0` | 1 | `UInt8` | `nalUnitHeaderLength` — length-prefix byte width used in kind 1 `FRAME` (normally **`4`**) |
| `1` | 1 | `UInt8` | `count` — number of parameter set NAL units (normally **`3`**: VPS, SPS, PPS) |
| repeated `count` times: | 2 | `UInt16` BE | `length` — byte length of this raw NAL unit |
| | `length` | `Byte[]` | Raw HEVC NAL unit bytes (**NO Annex-B start code `00 00 00 01` and NO length prefix!**) |

- **Header flags:** Mac sends kind 0 with `isKeyframe = 1` immediately before **every** keyframe (`SH/StreamCoordinator.swift:3090-3097`).
- **Required NALs:** Must include HEVC **VPS** (NAL unit type `32`, `(b0 >> 1) & 0x3F == 32`), **SPS** (type `33`), and **PPS** (type `34`).
- **SPS picture-size parsing on Android (`HevcSps.size`):** Android locates the NAL with type `33`, strips emulation-prevention bytes (`00 00 03`), and parses `pic_width_in_luma_samples`, `pic_height_in_luma_samples`, and conformance cropping window (`AND/protocol/Blobs.kt:46,100-158`). If SPS is missing or fails to parse, Android silently falls back to `1920×1080` (`AND/video/VideoDecoder.kt:215`).
- **Verified binary test vector** (`ANDT/ProtocolTest.kt:159-167`, 1512×948 stream):
  ```
  04 03
  00 18 40010c01ffff216000000300b0000003000003007b3c09
  00 22 420101216000000300b0000003000003007ba002f4803b9f79cf924489bf97136008
  00 08 4401c0252f053240
  ```

### 5.2 Kind 1 `FRAME` (Host → Device)
Binary payload (`SP/StreamMessage.swift:8`, `AND/protocol/Blobs.kt:71-95`):
- **One HEVC access unit** formatted as **length-prefixed NAL units (hvcC/AVCC style, NOT Annex B!)**:
  ```
  repeat until end of payload:
    length (nalUnitHeaderLength bytes, big-endian unsigned; normally 4 bytes)
    raw NAL unit bytes (length bytes, NO start code)
  ```
- **Strict framing check on Android:** `ParameterSets.toAnnexB` walks the payload and requires `off == frame.size` with every `length >= 0` and within bounds; any Annex-B start codes (`00 00 00 01`) or trailing garbage cause `toAnnexB` to return `null` and silently drop the entire frame (`AND/protocol/Blobs.kt:72-95`, `AND/video/VideoDecoder.kt:109`).
- **Verified conversion vector** (`ANDT/ProtocolTest.kt:172-175`):
  - Input (`nalLength = 4`): `00 00 00 02 26 01 00 00 00 01 7F`
  - Android converts in-place to Annex B: `00 00 00 01 26 01 00 00 00 01 7F`
- **CRITICAL (`isKeyframe` header byte):**
  - Header byte `9` **MUST be `1`** on every IDR/CRA keyframe and `0` on inter frames.
  - After decoder start, rebuild, overflow (`pending.size >= 30`), or oversized frame drop, Android sets `needKeyframe = true` and **silently drops every frame where `isKeyframe == false`** (`AND/video/VideoDecoder.kt:108,114-118,320`).
  - Android passes `MediaCodec.BUFFER_FLAG_KEY_FRAME` based solely on this header byte (`AND/video/VideoDecoder.kt:326`).
  - *Windows Media Foundation / NVENC / AMF / QuickSync note:* Most Windows HEVC encoders output **Annex-B** (`00 00 00 01` / `00 00 01`) with VPS/SPS/PPS inline before IDR frames. A Windows host MUST: (1) split the Annex-B byte stream into NAL units, (2) extract VPS (32), SPS (33), PPS (34) into kind 0 `PARAMETER_SETS`, and (3) repack the VCL/non-parameter-set NALs of the access unit with **4-byte big-endian length prefixes** for kind 1 `FRAME`.
- **Header `timestamp` meaning:**
  - Host wall-clock Unix epoch seconds (`Double`) when the frame was encoded (`SP/StreamMessage.swift:107`, `SH/StreamCoordinator.swift:3089`).
  - Android uses it for:
    1. `frameAgeMs = max(0, ((now - hostTimestamp) * 1000).toInt())` (`AND/net/Session.kt:133-136`).
    2. Audio/video sync (`MacSound.onVideoFrame`, `AND/client/SillClient.kt:590`).
    3. `MediaCodec` PTS: `ptsUs = max((hostTimestamp * 1_000_000).toLong(), lastPts + 1)` — strictly increasing microseconds (`AND/video/VideoDecoder.kt:127-131`).

### 5.3 Codec Profile, Color & Android `MediaCodec` Behavior
- **Encoder parameters (Mac reference):** HEVC Main profile (`kVTProfileLevel_HEVC_Main_AutoLevel`), 8-bit 4:2:0 full-range NV12 (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`), sRGB / SDR, **no B-frames** (`AllowFrameReordering = false`), real-time (`RealTime = true`), 4 s safety max keyframe interval (`MaxKeyFrameInterval = fps * 4`), low-latency rate control (`SH/HEVCEncoder.swift:182-194`, `SH/WindowCapture.swift:36,40`). A Windows host MUST disable B-frames (`maxBFrames = 0` / low-delay P) and emit 8-bit HEVC Main profile (`general_profile_idc = 1`).
- **Android `MediaCodec` configuration (`AND/video/VideoDecoder.kt:215-276`):**
  - Decoder selection (`decoderFor(w, h)`): prefers non-secure hardware `video/hevc` codec supporting `isSizeSupported(w, h)`, falling back to non-secure software HEVC codec (`AND/video/VideoDecoder.kt:337-347`).
  - `MediaFormat`:
    - `MIMETYPE_VIDEO_HEVC` (`"video/hevc"`), `width = w`, `height = h` (from SPS, fallback `1920×1080`).
    - `"csd-0"` = `00 00 00 01 || set[0] || 00 00 00 01 || set[1] || ...` (`AND/protocol/Blobs.kt:39-43`, `AND/video/VideoDecoder.kt:227`).
    - `KEY_LOW_LATENCY = 1` (API 30+), `KEY_PRIORITY = 0`, `KEY_OPERATING_RATE = 32767`, `"vendor.low-latency.enable" = 1`.
    - `KEY_MAX_INPUT_SIZE = max(w * h, 2 * 1024 * 1024)` (`AND/video/VideoDecoder.kt:232`).
  - **Input buffer size gotcha (`AND/video/VideoDecoder.kt:317-323`):** Although wire framing allows up to `32 MiB` for kind 1, `VideoDecoder.feed()` checks `if (f.data.size > buf.capacity())` and **drops the frame + demands a new keyframe** if a single encoded frame exceeds the MediaCodec input buffer (configured to `max(w*h, 2 MiB)`). Keep individual keyframes well under `2 MiB`!
  - **What triggers a decoder reset (`rebuild`):**
    1. Any `PARAMETER_SETS` whose `nalLength`, `sets.size`, or any set's bytes differ from the active `sets` (`AND/video/VideoDecoder.kt:98-103`). Identical `PARAMETER_SETS` are a no-op while `codec != null`, so re-sending unchanged kind 0 before every keyframe is safe and expected!
    2. `setOutputSurface` failure during surface transition (`AND/video/VideoDecoder.kt:83-86`).
    3. Non-transient `MediaCodec.CodecException` (up to 5 rebuilds per 10 s; `AND/video/VideoDecoder.kt:296-303`).
  - **Unsupported size fallback:** If `decoderFor(w, h) == null`, or `configure()` fails 3 times within 10 s, Android triggers `onUnsupportedSize(w, h)`: if `shownSettings.captureScale > 1.0`, Android sends kind 17 `{"token":N,"captureScale":1.0}` (`AND/video/VideoDecoder.kt:221-240`, `AND/client/SillClient.kt:916-925`).

### 5.4 Keyframe Requests (Kind 44 `KEYFRAME_REQUEST`)
- **Direction:** Device → Host. **Payload:** empty (0 bytes) (`SP/StreamMessage.swift:87-93`, `AND/protocol/Wire.kt:56`).
- **Client trigger & backoff (`KeyframeRecovery`):** Sent when a previously showing decoder is interrupted (codec error, surface error, queue overflow >= 30, oversized frame) while app is foreground and `active != None`. Minimum spacing `2.0 s`, doubling per retry up to `32.0 s`; considers a request unanswered after `max(4.0 s, 4 × rttMaxMs / 1000)` (`AND/client/KeyframeRecovery.kt:57-84`, `AND/client/SillClient.kt:866-882`).
- **Host behavior:** Rate-limit to at most 1/s per connection (`SP/StreamMessage.swift:93`). Force the encoder to emit an immediate keyframe (kind 0 + kind 1 with `isKeyframe = 1`); if the captured window is static and no new frame is arriving, **re-encode the last captured frame** (Mac waits 50 ms for a natural frame, then re-encodes the cached pixel buffer; `SH/StreamCoordinator.swift:793-797`).

---

## 6. Viewport (Kind 9) & Host Sizing Algorithm

### 6.1 Kind 9 `VIEWPORT` (Device → Host)
```json
{"width":1133,"height":744,"fps":60,"localCursor":true,"scale":1.0}
```
(`SP/Viewport.swift:11-45`, `AND/protocol/Payloads.kt:80-85`, `AND/client/SillClient.kt:960-994`).

| Field | Type | Units / Meaning | Source |
|---|---|---|---|
| `width` | `Double` | Stream panel width in **device points** (Android **`dp`** = `px / density`, NOT raw pixels!). Valid range: `1.0..16384.0`. | `AND/protocol/Payloads.kt:77,82`, `AND/client/SillClient.kt:960`, `SP/Viewport.swift:95` |
| `height` | `Double` | Stream panel height in **device points** (Android **`dp`**). Valid range: `1.0..16384.0`. | `AND/protocol/Payloads.kt:77,82`, `SP/Viewport.swift:95` |
| `scale` | `Double?` | Text scale (`Aa` slider): **device points per host logical point**. Omitted (`nil`) = **"Off"** (leave host window alone). Valid range: `0.25..4.0`. Android UI detents: `Off` (omitted), `0.5`, `0.75`, `1.0`, `1.25`, `1.5`. | `SP/Viewport.swift:7-14,97`, `AND/protocol/Policies.kt:36-46` |
| `fps` | `Int?` | Desired refresh rate ceiling. Android computes `min(max(30, displayFps), max(30, decoderMaxRate(videoW, videoH)))`, capped at `60` if `thisConnectionAway` (defaults to `true` before kind 16!) or Battery Saver is on. `nil` means `60`. | `AND/client/SillClient.kt:973-980`, `SP/Viewport.swift:18-22` |
| `localCursor` | `Bool?` | Android always sends `true` (`AND/protocol/Payloads.kt:80,82`). Host always excludes OS cursor from captured video and sends cursor shapes via kind 14 (`SP/Viewport.swift:15-17`, `SH/StreamCoordinator.swift:3112`). |
| `room` | `ViewportRoom?` | `{width: Double, height: Double}` (`1..16384`). **Swift vs. Kotlin diff:** Sent by newer iOS clients (`SP/Viewport.swift:31,69-74`); **never sent by Android** (`AND/protocol/Payloads.kt:80-85`). |
| `screen` | `ViewportScreen?` | `{pixelWidth: Int, pixelHeight: Int, scale: Double, phone: Bool?}`. **Swift vs. Kotlin diff:** Sent by newer iOS clients (`SP/Viewport.swift:37,53-62`); **never sent by Android** (`AND/protocol/Payloads.kt:80-85`). |

- **Client send timing:** Sent immediately upon first `WINDOW_LIST` (if panel measured), otherwise debounced by **250 ms** on panel resize, `Aa` change, or `onVideoSize` change; deduplicated by exact JSON string (`AND/client/SillClient.kt:735-736,825,982-994`).
- **Host validation (`ViewportBounds`):** Refuse the entire kind 9 message (keep previous viewport, ignore `fps` too) if JSON fails to decode, `width`/`height` not in `1..16384`, `scale` (if present) not in `0.25..4.0`, or `room` (if present) not in `1..16384` (`SP/Viewport.swift:92-114`, `SH/StreamCoordinator.swift:1863-1876`).

### 6.2 Host Sizing, Scaling & Encode-Dimension Algorithm
Summary of `SP/Viewport.swift`, `SH/CaptureScale.swift`, `SH/WindowSizer.swift`, and `SH/StreamCoordinator.swift`:

1. **Window Resize (Regular Mode — `fitToViewport`, `SH/StreamCoordinator.swift:2378-2393`):**
   - Applies **only** when streaming a `.window(id)` (Desktop ignores `scale`).
   - If `scale == nil` ("Off"): do not resize; if the same connection previously had a non-nil `scale` and transitioned to `nil`, restore all previously fitted windows to their saved pre-Sill frames (`SH/StreamCoordinator.swift:1881-1887`).
   - If `scale != nil`:
     ```
     targetW_pt = round(viewport.width  / scale)   // host logical points (on Windows: DIPs at 96 DPI)
     targetH_pt = round(viewport.height / scale)
     ```
   - Skip resize if `|currentW - targetW| <= 2 && |currentH - targetH| <= 2` (`SH/StreamCoordinator.swift:2382`).
   - Resize window via OS API (on Windows: convert DIPs to physical px via window DPI or monitor scale factor, `SetWindowPos`, clamp to app minimum size). Save pre-Sill bounds so the window is restored when unselected, `Aa` turned Off, or client disconnects (`SH/StreamCoordinator.swift:2375-2385`).
2. **Capture Pixel Scale (`CaptureScale.effective`, `SH/CaptureScale.swift:44-47`):**
   - `effectiveScale = min(captureScaleKnob, displayScale)` (where `captureScaleKnob` is `2.0` Retina or `1.0` Standard, capped to `1.0` on software encoder). Never upscale past the monitor's native pixel scale! (On Windows: `displayScale = windowDpi / 96.0`, or simply capture native pixels at `1.0×` or downscaled by `0.5×` when `captureScaleKnob == 1.0` on HiDPI monitors.)
3. **Even HEVC Encode Dimensions (`SH/CaptureScale.swift:54-88,215`):**
   - HEVC 4:2:0 requires even pixel dimensions.
   - **Displays / Desktop / downscaled captures:** `evenPixels(v) = floor(v) & ~1` (`SH/CaptureScale.swift:215`).
   - **Window captured 1:1 at its display's native scale (`effectiveScale == displayScale`):** round **up** to even (`whole = ceil(points * e - 0.001); px = whole + (whole & 1)`) so an odd-width window is padded by 1 black column rather than blurred by shrinking 1117 → 1116 (`SH/CaptureScale.swift:75-82`).
4. **Hardware Encoder Ceiling (`EncoderLimit.held`, `SH/CaptureScale.swift:199-209`, `SH/StreamCoordinator.swift:3066-3071`):**
   - If the hardware encoder cannot accept `width×height` and `longer = max(width, height) > 4096`:
     ```
     w = max((width  * 4096 / longer) & ~1, 2)
     h = max((height * 4096 / longer) & ~1, 2)
     ```
   - Also keep within the Android device's decoder limits (if Android replies with kind 17 `captureScale: 1.0`, drop scale to `1.0`).
5. **Stream FPS & Bitrate (`SH/StreamCoordinator.swift:1892,2415`, `SP/HostSettings.swift:68,122`):**
   - `streamFPS = min(settings.maxFPS, max(connectedClientFPS))` (floor `24`, default `60`, capped at `60` on software encoder).
   - `targetBitrateBps = settings.bitrate * streamFPS / 60` (`settings.bitrate` is defined per 60 fps).
6. **Virtual Display Mode (Mac-specific, optional on Windows):**
   - Envelope = `clamp(ceil(max(panelW, panelH) / 0.5), 800..4096)` square at 2× (`SH/CaptureScale.swift:147-166`).
   - Window size = `clamp(round(panel / (scale ?? 1.0)), 1..65536)` (`SH/CaptureScale.swift:175-190`).

---

## 7. Input (Kind 8), Gestures (Kind 28), Host Pointer (Kind 26) & Cursor Shape (Kind 14)

### 7.1 Coordinate Space & Edge Clamping
- All `x` and `y` coordinates in kinds 8 and 26 are **normalized fractions `[0.0, 1.0]` of the streamed video frame**, top-left origin (`(0,0)` top-left, `(1,1)` bottom-right) (`SP/Input.swift:3-5`).
- **CRITICAL (`InputLanding` edge clamp):** Clients send `x = 1.0` and `y = 1.0` inclusive (e.g., trackpad/drag reaching the bottom-right edge). Mapping naively to `rect.minY + 1.0 * rect.height` lands at `rect.maxY` — **one pixel past the window/display**, onto an adjacent monitor or underlying window! Clamp `x, y` to `[0.0, 1.0]` (NaN → `0.0`) and clamp target coordinates to `[rect.minX, rect.maxX - 1px]` and `[rect.minY, rect.maxY - 1px]` (`SH/CaptureScale.swift:217-250`, `SH/InputInjector.swift:128-134`).

### 7.2 Kind 8 `INPUT` (Device → Host)
Exact Swift `Codable` JSON shapes (`SP/Input.swift:6-39`, `AND/protocol/Payloads.kt:36-67`, `ANDT/ProtocolTest.kt:180-186`):

#### 1. Pointer
```json
{"pointer":{"_0":"leftDown","x":0.5,"y":0.25}}
```
- `_0` (`PointerAction`): `"move"`, `"leftDown"`, `"leftUp"`, `"rightDown"`, `"rightUp"`.
- `x`, `y`: `Double` frame fractions (`0.0..1.0`).
- **Client coalescing:** Android throttles `"move"` to at most **1 every 8 ms** (keeping latest), flushing any pending `"move"` before sending any non-move kind 8 or kind 47 (`AND/net/Session.kt:86,95-130`).
- **Host responsibilities (`SH/InputInjector.swift:26-27,222-286`):**
  - Track left/right button state: move while down = drag (on Windows `SendInput` `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE` naturally drags while button is held).
  - Multi-click detection (double/triple-click) is standard on OS mouse down (Mac manually stamps `mouseEventClickState` within `0.35 s` and `12 pt` slop; Windows generates `WM_LBUTTONDBLCLK` automatically from consecutive `MOUSEEVENTF_LEFTDOWN` events).
  - Track button ownership and release held buttons if client is revoked (`SH/KeyStrokes.swift:360-364`).

#### 2. Scroll
```json
{"scroll":{"x":0.5,"y":0.5,"dx":0.01,"dy":-0.02}}
```
- `x`, `y`: `Double` frame fractions where scroll should land (move pointer / target window under `(x, y)` before scrolling; `SH/InputInjector.swift:456-459`).
- `dx`, `dy`: `Double` **fractions of the frame width and height** the content should move.
- **Sign convention (CRITICAL):** **Natural scrolling sign** (`SP/Input.swift:17-20`, `SH/InputInjector.swift:290-298`):
  - **Positive `dy`** → content moves **DOWN** (viewport scrolls **UP** toward top of document; on Windows `MOUSEEVENTF_WHEEL`, positive `dwData` = scroll UP toward top of document, matching `dy > 0`!).
  - **Positive `dx`** → content moves **RIGHT** (viewport scrolls **LEFT**; on Windows `MOUSEEVENTF_HWHEEL`, positive `dwData` = scroll RIGHT, which is **OPPOSITE** to `dx > 0`, so negate `dx` for `MOUSEEVENTF_HWHEEL`!).
- **Scaling & fractional remainder:** Multiply `dx * rect.width`, `dy * rect.height` to get logical pixels/points, and **accumulate sub-unit rounding remainders** across events (`SH/InputInjector.swift:118,303-314`), otherwise slow drags and momentum tails round to 0 and stall. (On Windows, `WHEEL_DELTA = 120` typically corresponds to ~3 lines / ~36–60 px; accumulate fractional wheel ticks across scroll events.) Reject non-finite (`NaN`/`Infinity`) deltas (`SH/InputInjector.swift:307`).

#### 3. Scroll Gesture Phase
```json
{"scrollGesture":{"_0":"began","x":0.1,"y":0.2}}
```
- `_0` (`ScrollPhase`): `"began"`, `"ended"`, `"momentumBegan"`, `"momentumEnded"`.
- `x`, `y`: `Double` frame fractions.
- Brackets `.scroll` deltas (`began` → deltas → `ended`, then optionally `momentumBegan` → decaying deltas → `momentumEnded`; Android generates decaying momentum deltas itself).
- On macOS, maps to `CGScrollPhase` / `CGMomentumScrollPhase` with idle watchdogs (2.0 s gesture, 0.5 s momentum; `SH/InputInjector.swift:333-436`). On Windows, safe to reset accumulated scroll remainder on `"began"` and ignore the other phases (all scrolling deltas arrive as `.scroll`).

#### 4. Typed Text
```json
{"text":{"_0":"hi\n\u0008"}}
```
- `_0`: UTF-8 string (may contain multiple characters, emoji, combining sequences, CJK).
- **Control-character rules (`SH/TypedText.swift:22-33`, `SH/InputInjector.swift:476-512`):**
  - `"\n"`, `"\r"`, or `"\r\n"` (one CRLF = one Return!) → inject **Return/Enter** key press + release (NO modifiers).
  - `"\t"` → inject **Tab** key press + release (NO modifiers).
  - `"\u{0008}"` (BS) → inject **Backspace** key press + release (NO modifiers).
  - Any other grapheme/UTF-16 code unit → inject as **Unicode text with NO modifiers** (on Windows: `SendInput` with `KEYEVENTF_UNICODE` per UTF-16 code unit, releasing any held modifier keys first so a latched modifier never corrupts typed text; `SH/KeyStrokes.swift:96-98`).

#### 5. Hardware / Shortcut Key
```json
{"key":{"hidUsage":44,"down":true,"modifiers":1048576}}
```
- `hidUsage`: `UInt16` — USB HID Keyboard/Keypad Page (Page `0x07`) usage ID.
- `down`: `Bool` — `true` = key down, `false` = key up.
- `modifiers`: `UInt64` — bitmask (`UIKeyModifierFlags` / `CGEventFlags` bit positions; `AND/protocol/Payloads.kt:62-67`, `SH/KeyStrokes.swift:166-182`):

| Modifier | Bit | Hex | Decimal | Notes |
|---|---|---|---|---|
| Caps Lock | `1 << 16` | `0x010000` | `65536` | Decoded by Mac; Android treats Caps Lock as local state and never sets this bit (`AND/client/Keys.kt:53`). |
| Shift | `1 << 17` | `0x020000` | `131072` | |
| Control | `1 << 18` | `0x040000` | `262144` | |
| Option / Alt | `1 << 19` | `0x080000` | `524288` | Android hardware Alt maps here (`AND/client/Keys.kt:38`). |
| Command / Meta / Win | `1 << 20` | `0x100000` | `1048576` | Android hardware Meta/Win AND UI shortcut bar (`⌘C`, `⌘V`, `⌘Space`, etc.) map here (`AND/client/Keys.kt:39`). |

- **Complete Supported USB HID Usage Table (`AND/client/Keys.kt:85-125`, `SH/KeyStrokes.swift:186-234`):**

| HID Usage (Hex) | Key | HID Usage (Hex) | Key |
|---|---|---|---|
| `0x04`–`0x1D` | `A`–`Z` | `0x3A`–`0x45` | `F1`–`F12` |
| `0x1E`–`0x26` | `1`–`9` | `0x4A` | Home |
| `0x27` | `0` | `0x4B` | Page Up |
| `0x28` | Return / Enter | `0x4C` | Forward Delete |
| `0x29` | Escape | `0x4D` | End |
| `0x2A` | Backspace (Delete) | `0x4E` | Page Down |
| `0x2B` | Tab | `0x4F` | Right Arrow |
| `0x2C` | Space | `0x50` | Left Arrow |
| `0x2D` / `0x2E` | `-` / `=` | `0x51` | Down Arrow |
| `0x2F` / `0x30` / `0x31` | `[` / `]` / `\` | `0x52` | Up Arrow |
| `0x33` / `0x34` / `0x35` | `;` / `'` / `` ` `` | `0xE0` / `0xE4` | Left / Right Control |
| `0x36` / `0x37` / `0x38` | `,` / `.` / `/` | `0xE1` / `0xE5` | Left / Right Shift |
| `0x39` | Caps Lock | `0xE2` / `0xE6` | Left / Right Option (Alt) |
| | | `0xE3` / `0xE7` | Left / Right Command (Meta/Win) |

- **Critical Host Key-Handling Details:**
  - Android sends shortcuts by pressing modifier HID usages (`0xE0..0xE3`) in order `⌃ ⇧ ⌥ ⌘`, pressing+releasing the main key, then releasing modifier keys in reverse order (`AND/client/SillClient.kt:1077-1087`). However, older clients (or single-key events) may carry modifier bits on the key without sending `0xE0..0xE7` key events, so a host should handle both!
  - **Key release on disconnect:** Host MUST track every key currently held down per client and inject `keyUp` (non-modifiers first, then modifiers) when that client disconnects (`SH/KeyStrokes.swift:100-122`, `SH/InputInjector.swift:558-564`).
  - **Hardware keyboard character keys vs. `WindowList.keyRepeat`:** Android only sends hardware keyboard letter/digit/punctuation keys via `.key` when `WindowList.keyRepeat >= 1` (expecting the host to auto-repeat held keys); otherwise it routes printable keys through Android's text system as `.text` (`SP/Switcher.swift:63-70`, `AND/client/Keys.kt:71-78`).
  - *Windows ergonomics note:* Android's on-screen shortcut bar and clipboard auto-paste send `Command` (`0xE3`, `1 << 20`, e.g., `⌘V` = `0x19` + `Command`, `AND/clipboard/ClipboardSync.kt:390`). Deciding whether to map `0xE3` to `VK_LWIN` or remap to `VK_LCONTROL` is a Windows host UX policy (wire protocol strictly uses HID `0xE3` / bit 20).

### 7.3 Kind 28 `GESTURE` (Device → Host)
```json
{"gesture":"swipeUp","fingers":3}
```
(`SP/Gesture.swift:13-40`, `AND/protocol/Payloads.kt:149`, `AND/client/SillClient.kt:1103-1110`).
- Sent **only** when `WindowList.gestures >= 1` (and client switches to `{"desktop":{}}` first if a window was active).
- `gesture`: `"swipeUp"` (Mission Control / Task View), `"swipeDown"` (App Exposé), `"swipeLeft"` (next desktop/Space), `"swipeRight"` (previous desktop/Space), `"pinch"` (Apps/Launchpad), `"spread"` (Show Desktop).
- `fingers`: `Int?` (`3` or `4`, informational).

### 7.4 Kind 26 `MAC_POINTER` (Host → Device)
Over source:
```json
{"inside":true,"seen":12,"x":0.4213,"y":0.1873}
```
Outside source:
```json
{"inside":false,"seen":12}
```
(`SP/Pointer.swift:10-44`, `AND/protocol/Payloads.kt:411-420`, `AND/client/SillClient.kt:610-614`, `SH/PointerWatch.swift:44-62`).
- `x`, `y`: `Double?` frame fractions (`0 <= x < 1`, `0 <= y < 1`, rounded to 4 decimal places; omitted when `inside == false`).
- `inside`: `Bool?` (`true` iff host pointer is inside streamed rect and window is on-screen).
- `seen`: `Int?` — exact count of kind 8 `INPUT` messages the host has read on **this connection** so far! Android **drops** any kind 26 where `p.seen < session.inputsOnSession || session.moveWaiting` (`AND/client/SillClient.kt:612`).
- Sent only when the host's physical mouse (or another client) moves the pointer — NOT while this client is driving — and only when the report changes (`SH/PointerControl.swift:32-102`, `SH/StreamServer.swift:317-340`).

### 7.5 Kind 14 `CURSOR_SHAPE` (Host → Device)
Binary payload (`> 16` bytes; `SP/Viewport.swift:215-232`, `AND/protocol/Blobs.kt:25-29`):

| Offset | Size | Type | Endianness | Field |
|---|---|---|---|---|
| `0` | 4 | `Float32` | Big-Endian | `hotX` (hotspot X in logical points from top-left) |
| `4` | 4 | `Float32` | Big-Endian | `hotY` (hotspot Y in logical points from top-left) |
| `8` | 4 | `Float32` | Big-Endian | `width` (cursor display width in logical points) |
| `12` | 4 | `Float32` | Big-Endian | `height` (cursor display height in logical points) |
| `16` | `N` | `Byte[]` | — | RGBA PNG bytes (typically 2× pixel resolution, `N >= 1`) |

- Android decodes the PNG with `BitmapFactory.decodeByteArray` and renders it at `(width.dp, height.dp)` offset by `(-hotX.dp, -hotY.dp)` (`AND/client/SillClient.kt:606-609`, `AND/ui/VideoPanel.kt:156-165`).
- Mac polls cursor shape at 20 Hz while streaming and sends only when changed (plus once on connect; `SH/CursorShapeWatcher.swift:32-60`, `SH/StreamCoordinator.swift:5688-5690`).

---

## 8. Settings (16/17), Ping/Pong (10/11), Stats (12), Tick (13) & All Other Kinds

### 8.1 Kind 16 `HOST_SETTINGS` (Host → Device) & Kind 17 `CHANGE_SETTINGS` (Device → Host)
**Kind 16 `HostSettingsState` JSON (`SP/HostSettings.swift:201-293`, `AND/protocol/Payloads.kt:300-367`):**
```json
{
  "settings": {
    "maxFPS": 60,
    "bitrate": 15000000,
    "captureScale": 1.0,
    "prioritizeSpeed": false,
    "virtualDisplay": false,
    "directWireless": false,
    "sendAudio": false,
    "virtualDesktop": false,
    "virtualDesktopApps": false
  },
  "persistent": true,
  "virtualDisplayAvailable": false,
  "virtualDisplayNote": null,
  "softwareEncoder": false,
  "stream": {"width": 1920, "height": 1080, "fps": 60, "mbps": 15, "onVirtualDisplay": false},
  "answering": 3,
  "away": {
    "homeBitrate": 15000000, "homeCaptureScale": 2.0,
    "awayBitrate": 4000000, "awayCaptureScale": 1.0,
    "thisConnectionAway": true, "awayRunning": true
  },
  "link": {"state": "behind", "withheldPerSecond": 12, "bitrate": 15000000, "carriedKbps": 3200, "suggestedBitrate": 4000000, "suggestedCaptureScale": 1.0},
  "audioNote": null,
  "sessionPaired": true,
  "virtualDesktopState": {"available": false, "note": "Not supported", "shown": false, "size": "1218x800@2", "hz": 60}
}
```

- **Android parser strictness (CRITICAL — `AND/protocol/Payloads.kt:319-366`):**
  - **REQUIRED** (missing or wrong type fails the entire `HostSettingsState.parse()` → returns `null`!):
    - `settings` object AND its 5 core keys: `maxFPS` (`Int`), `bitrate` (`Int`), `captureScale` (`Double`), `prioritizeSpeed` (`Bool`), `virtualDisplay` (`Bool`).
    - If `virtualDesktopState` is present (non-null): `available` (`Bool`) and `shown` (`Bool`) are **required** (`getBoolean`).
  - **Optional** (omit when unsupported/absent; Android never sends kind 17 for optional settings omitted by host, `AND/client/SettingsLedger.kt:47-61`):
    - Inside `settings`: `directWireless`, `sendAudio`, `virtualDesktop`, `virtualDesktopApps`.
    - Top-level: `persistent` (default `false`), `virtualDisplayAvailable` (default `false`), `virtualDisplayNote`, `softwareEncoder` (default `false`), `stream`, `answering`, `away`, `link`, `audioNote`, `sessionPaired`, `virtualDesktopState`.
- **Allowed `SettingsChoices` (`SP/HostSettings.swift:367-384`, `AND/protocol/Payloads.kt:370-379`):**
  - `maxFPS`: `60`, `120`
  - `captureScale`: `2.0` (Retina), `1.0` (Standard)
  - `bitrate` (bps per 60 fps): `4_000_000` (Low), `8_000_000` (Efficient), `15_000_000` (Balanced), `25_000_000` (High), `40_000_000` (Pro), `80_000_000` (Ultra), `150_000_000` (Extreme)
  - `prioritizeSpeed`, `virtualDisplay`, `directWireless`, `sendAudio`, `virtualDesktop`, `virtualDesktopApps`: `Bool`
- **Kind 17 `HostSettingsChange` JSON (`SP/HostSettings.swift:299-337`, `AND/protocol/Payloads.kt:119-131`):**
  ```json
  {"token":7,"bitrate":15000000}
  ```
  - Contains `token` (strictly increasing `Int`) plus ONLY the changed field(s).
  - **Host reply rule:** For every decodable kind 17, the host **MUST** send back one kind 16 `HostSettingsState` to that connection with `"answering": change.token` (even if fields were refused or rate-limited — in which case keep the old values so Android's `SettingsLedger` clears the pending pick and displays `"<name> kept its setting."`) (`SP/HostSettings.swift:297-298`, `SH/StreamCoordinator.swift:1936-1943`, `AND/client/SettingsLedger.kt:69-81`, `AND/client/SillClient.kt:780-783`).
  - If unanswered after `max(4000 ms, 4 × rttMaxMs)`, Android reverts the UI and shows `"<name> didn’t answer. Try again."` (`AND/client/SillClient.kt:660,1019`).
  - Permission gating in Mac host (`SH/DeviceSettings.swift:94-136`): `directWireless` only from paired home session; `virtualDesktop` & `virtualDesktopApps` only from paired session; `virtualDisplay: true` only when `virtualDisplayAvailable`; values validated against `SettingsChoices`.

### 8.2 Kind 10 `PING`, Kind 11 `PONG`, Kind 12 `CLIENT_STATS`, Kind 13 `TICK`
- **Kind 10 `PING` (Device → Host) & Kind 11 `PONG` (Host → Device):**
  - Regular keepalive/RTT probe: **8-byte** big-endian IEEE-754 `Double` (client monotonic seconds), sent every 250 ms (`AND/net/Session.kt:77,196`).
  - Clipboard Paste receipt probe: **16-byte** random nonce, sent immediately after kind 32 Paste (`AND/clipboard/ClipboardSync.kt:347-348`, `AND/net/Session.kt:176-182`).
  - **Host rule:** On any kind 10, echo the **exact payload bytes unchanged** as kind 11 `PONG` as fast as possible (`SP/StreamMessage.swift:19-20`).
- **Kind 12 `CLIENT_STATS` (Device → Host):** Sent once per second (`AND/net/Session.kt:78,205-226`, `AND/protocol/Payloads.kt:90-99`, `SP/Viewport.swift:181-202`):
  ```json
  {"fps":60,"frameAgeMs":18,"rttMs":4,"device":"Pixel Tablet (tangorpro)","frameAgeMaxMs":32,"rttMaxMs":9,"audioBehindMs":24,"audioLate":0}
  ```
  - `-1` means no sample in the preceding second (`fps` = frames received in last second; `frameAgeMs`/`rttMs` = medians; `frameAgeMaxMs`/`rttMaxMs` = maxima; `audioBehindMs`/`audioLate` omitted until audio has played). Safe for host to ignore or log.
- **Kind 13 `TICK` (Host → Device):** 0-byte payload (`SP/StreamMessage.swift:22-23`, `SH/StreamServer.swift:256-299`). Discarded by Android (`AND/net/Session.kt:183`), refreshes socket liveness.

### 8.3 Complete Message Kind Reference (Kinds 0–64)
| Kind | Name | Dir | Payload | Optional / Ignorable by Host? | Source |
|---|---|---|---|---|---|
| `0` | `PARAMETER_SETS` | H→D | Binary (`nalLen`, `count`, `[len, NAL]...`) | **No** — required before any video frame | `SP/StreamMessage.swift:7`, `AND/protocol/Blobs.kt:37-69` |
| `1` | `FRAME` | H→D | Binary (length-prefixed HEVC NALs) | **No** — video frames | `SP/StreamMessage.swift:8`, `AND/protocol/Blobs.kt:71-95` |
| `2` | `WINDOW_LIST` | H→D | JSON `WindowList` | **No** — required within 10 s of connect | `SP/StreamMessage.swift:10`, `AND/client/SillClient.kt:399-401` |
| `3` | `THUMBNAIL` | H→D | Binary (`windowID:4` + JPEG) | Optional (required for v1 switcher thumbnails) | `SP/StreamMessage.swift:11`, `AND/protocol/Blobs.kt:12-16` |
| `4` | `APP_ICON` | H→D | Binary (`len:2` + `bundleID` + PNG) | Yes — host may never send (switcher omits icons) | `SP/StreamMessage.swift:12`, `AND/protocol/Blobs.kt:18-23` |
| `5` | `APP_LIST` | H→D | JSON `[AppInfo]` | Yes — host may never send ("All apps" stays empty) | `SP/StreamMessage.swift:13`, `AND/protocol/Payloads.kt:218-224` |
| `6` | `SELECT_SOURCE` | D→H | JSON `StreamSource` | **No** — client picks desktop/window | `SP/StreamMessage.swift:15`, `AND/protocol/Payloads.kt:70` |
| `7` | `LAUNCH_APP` | D→H | JSON `{"bundleID":...}` | Yes — never sent if kind 5 `APP_LIST` is never sent; safe to ignore | `SP/StreamMessage.swift:16`, `AND/protocol/Payloads.kt:72` |
| `8` | `INPUT` | D→H | JSON `InputEvent` | **No** — pointer, scroll, text, keys | `SP/StreamMessage.swift:17`, `AND/protocol/Payloads.kt:41-59` |
| `9` | `VIEWPORT` | D→H | JSON `Viewport` | **No** (for window resize); safe to ignore if not resizing | `SP/StreamMessage.swift:18`, `AND/protocol/Payloads.kt:80-85` |
| `10` | `PING` | D→H | 8 B `Double` BE (or 16 B nonce) | **No** — must echo as kind 11 `PONG` for liveness & RTT | `SP/StreamMessage.swift:19`, `AND/net/Session.kt:176-182,196` |
| `11` | `PONG` | H→D | Exact echo of kind 10 payload | **No** — keeps client liveness alive when video is idle | `SP/StreamMessage.swift:20`, `AND/net/Session.kt:176-182` |
| `12` | `CLIENT_STATS` | D→H | JSON `ClientStats` | Yes — host may safely ignore | `SP/StreamMessage.swift:21`, `AND/net/Session.kt:222-225` |
| `13` | `TICK` | H→D | Empty (0 B) | Yes — host may never send (keepalive covered by `PONG`; sending 30 ms ticks only optimizes mobile Wi-Fi wake latency) | `SP/StreamMessage.swift:22-23`, `AND/net/Session.kt:183` |
| `14` | `CURSOR_SHAPE` | H→D | Binary (`4×Float32` BE + PNG) | Yes — host may never send (Android draws built-in fallback cursor) | `SP/StreamMessage.swift:24`, `AND/protocol/Blobs.kt:25-29` |
| `15` | `WINDOW_COMMAND` | D→H | JSON `{"id":UInt32,"action":...}` | Yes — host may safely ignore (long-press window menu does nothing) | `SP/StreamMessage.swift:25`, `AND/protocol/Payloads.kt:74` |
| `16` | `HOST_SETTINGS` | H→D | JSON `HostSettingsState` | Yes for minimal stream, **Recommended** (enables Settings UI and unsupported-size `captureScale: 1.0` fallback) | `SP/StreamMessage.swift:26`, `AND/client/SillClient.kt:781,916-925` |
| `17` | `CHANGE_SETTINGS` | D→H | JSON `HostSettingsChange` | Yes if kind 16 never sent (`SettingsLedger` sends nothing before first kind 16); if kind 16 IS sent, must answer with kind 16 `answering: token` | `SP/StreamMessage.swift:29`, `AND/client/SettingsLedger.kt:38,69-81` |
| `18` | `MAC_INFO` | H→D | JSON `SignedMacInfo` (Standard Base64!) | Yes — host may never send (Android keeps paired/typed addresses) | `SP/StreamMessage.swift:33`, `AND/client/SillClient.kt:793-812` |
| `19` | `PAIR_REQUEST` | D→H | JSON `PairRequest` (on `sill-pair/1`) | **No** — required for pairing | `SP/StreamMessage.swift:36`, `AND/net/Pairer.kt:68,115` |
| `20` | `PAIR_RESULT` | H→D | JSON `PairResult` (on `sill-pair/1`) | **No** — required for pairing | `SP/StreamMessage.swift:38`, `AND/net/Pairer.kt:120-130` |
| `21` | `PAIRING_WANTED` | D→H | Empty (0 B) | Yes — **Android never sends kind 21**; host may ignore | `SP/StreamMessage.swift:39`, `AND/protocol/Wire.kt:39` |
| `22` | `GOODBYE` | H→D | JSON `Goodbye` | Yes — host may omit (plain disconnect triggers auto-reconnect); send `"removed"` when unpairing a device | `SP/StreamMessage.swift:41`, `AND/client/SillClient.kt:632,666-676` |
| `23` | `HELLO` | D→H | JSON `Hello` (first message on `sill/1`) | Yes — host may read and ignore if not gating versions or using optional features | `SP/StreamMessage.swift:44`, `AND/net/Session.kt:75` |
| `24` | `MAC_MENU` | H→D | JSON `MacMenu` (top-level / items / press reply) | Yes — host may never send (Android hides menu bar button while `top` is empty) | `SP/MacMenu.swift:33-66`, `AND/client/SillClient.kt:694` |
| `25` | `PRESS_MENU_ITEM` | D→H | JSON `{"token","version?","id","title?"}` | Yes — never sent if kind 24 never sent; safe to ignore | `SP/MacMenu.swift:112-124`, `AND/protocol/Payloads.kt:142-147` |
| `26` | `MAC_POINTER` | H→D | JSON `{"inside","seen","x?","y?"}` | Yes — host may never send (client simply won't show physical mouse movements) | `SP/Pointer.swift:17-33`, `AND/client/SillClient.kt:610-614` |
| `27` | `FETCH_MENU` | D→H | JSON `{"token","version?","id?","title?"}` | Yes — Android sends `{"token":1}` once on first `WINDOW_LIST`; host may safely ignore (`MenuState` ignores unanswered subscription cleanly) | `SP/MacMenu.swift:95-109`, `AND/client/SillClient.kt:733-734` |
| `28` | `GESTURE` | D→H | JSON `{"gesture":String,"fingers":Int?}` | Yes — never sent unless `WindowList.gestures >= 1`; safe to ignore | `SP/Gesture.swift:13-40`, `AND/client/SillClient.kt:1105` |
| `32` | `CLIPBOARD` | Both | JSON `{"text?":String,"image?":Data,"stop?":Bool}` (256 KiB UTF-8 max text) | Yes — never sent by Android unless `WindowList.clipboard >= 1`; host may never send & ignore | `SP/Clipboard.swift:19-39`, `AND/client/SillClient.kt:760` |
| `43` | `AUDIO` | H→D | Type `1` (`0x01` + JSON `AudioFormat`, max 4096 B, Standard Base64 `cookie`) or Type `2` (`0x02` + `epoch:u16` + `seq:u32` + `flags:u8` + `count:u8` + `count×[len:u16,pkt]`, max 16384 B; AAC-ELD 48 kHz stereo) | Yes — host may never send (omit `sendAudio` in kind 16) | `SP/StreamMessage.swift:81`, `AND/audio/AudioMessage.kt:15-220` |
| `44` | `KEYFRAME_REQUEST` | D→H | Empty (0 B) | **Recommended** — if ignored, an interrupted Android decoder stays blank on a static window until content changes or next periodic IDR | `SP/StreamMessage.swift:87-93`, `AND/client/KeyframeRecovery.kt:6-16` |
| `47` | `NEXT_DISPLAY` | D→H | Empty (0 B) | Yes — never sent unless `WindowList.desktopDisplays >= 2`; safe to ignore | `SP/StreamMessage.swift:96-101`, `AND/client/SillClient.kt:931-936` |
| `64` | `TEXT_FOCUS` | H→D | JSON `{"editable":Bool,"secure":Bool?}` (**Android-only**, absent from Swift host checked here) | Yes — host may never send (Android simply does not auto-popup soft keyboard on text fields) | `AND/protocol/Wire.kt:61`, `AND/protocol/Payloads.kt:422-433`, `ANDT/TextFocusTest.kt:13-35` |

> **Undetermined / reserved kind numbers:** Kinds `29–31`, `33–42`, `45–46`, and `48–63` are mentioned only in comments as reserved/used by other PRs (`SP/StreamMessage.swift:70-85,94-95`) and have no wire definitions in either repository inspected here.

---

## 9. Minimal Host for v1

To let the unmodified Sill Android client **pair (by 12-digit code or link over Tailscale/LAN without Bonjour), show the window list with thumbnails, stream one window, send taps/keys/scroll, and resize the window**, a Windows C#/.NET host needs only the following minimal surface:

### 9.1 Required Transport & Pairing Surface
1. **Persistent Host Identity:** Generate once and persist: (a) an EC P-256 (`secp256r1`) keypair, (b) its self-signed X.509 v3 cert (valid dates, P-256 `ecdsa-with-SHA256`), (c) its 32-byte SPKI SHA-256 `fingerprint` and 16-char Crockford `macID`, and (d) an optional 32-byte `recognitionKey` (needed only if later adding Bonjour).
2. **Single TLS 1.3 TCP Listener (port 7455):**
   - `TCP_NODELAY = true`, `SO_KEEPALIVE = true`.
   - TLS 1.3 only, resumption disabled, ALPN `["sill/1", "sill-pair/1"]`, `ClientCertificateRequired = true`.
   - Custom cert validator: accept any self-signed client cert whose public key is P-256; extract `fp_device` (SPKI SHA-256).
   - For `sill/1`: reject if `fp_device` is not in the persisted paired-devices set.
   - For `sill-pair/1`: allow any valid P-256 client cert.
3. **Pairing Window (`sill-pair/1`):**
   - Generate a 12-digit Damm-checked code (+ 16-byte random `secret` if offering `sill://pair` link with `&a=<tailscale-ip>&p=7455`).
   - Read 1 kind 19 `PairRequest` (`<= 4096` B), verify `v == 1`, `method` in `{"code","qr"}`, and `proof_D` in constant time using TLS `fp_device` and `fp_mac`.
   - On match: persist `fp_device`, send kind 20 `{"ok":true,"proof":b64url(proof_M),"macID":macID,"name":hostName}` (plus `recognitionKey` if desired), close socket.
   - On mismatch/closed/expired/busy: send kind 20 `{"ok":false,"reason":...}` and close socket. Enforce 5-try cap + 5-min expiry + backoff.

### 9.2 Required Session Surface (`sill/1`)
1. **Framing loop:** 14-byte BE header reader/writer; enforce 1 MiB client payload cap; ignore unknown kinds cleanly.
2. **Consume kind 23 `HELLO`** (read and discard or log).
3. **Echo kind 10 `PING` → kind 11 `PONG`** immediately with identical payload bytes (8 B or 16 B) — this alone satisfies Android's `max(6 s, 4 × rtt)` liveness watchdog even when the window is static!
4. **Send kind 2 `WINDOW_LIST` immediately on connect** (and on window/active changes):
   - Minimal valid JSON: `{"macName":"My PC","windows":[...],"active":{"none":{}},"protocol":1}` (omit `gestures`, `clipboard`, `keyRepeat`, `desktopDisplays*`, `locked*` so Android doesn't send unsupported kinds!).
   - *Note:* When `active` is `{"none":{}}`, Android immediately sends kind 6 `{"desktop":{}}`; either stream the primary monitor for `"desktop"` or set `active` to an already-chosen window.
5. **Send kind 3 `THUMBNAIL`** (`windowID:u32 BE` + JPEG, e.g., ~208×132) for listed windows periodically (every 1–2 s while connected).
6. **Handle kind 6 `SELECT_SOURCE`:** Switch capture target (`window(id)` / `desktop` / `none`), broadcast updated kind 2 `WINDOW_LIST` with new `active`.
7. **Stream Video (kind 0 `PARAMETER_SETS` + kind 1 `FRAME`):**
   - Encode 8-bit HEVC Main, no B-frames, even dimensions, keyframes `< 2 MiB`.
   - Strip Annex-B start codes from VPS/SPS/PPS into kind 0 (`nalUnitHeaderLength = 4`, `count = 3`).
   - Repack each frame's NALs with 4-byte BE lengths into kind 1, setting header `isKeyframe = 1` on IDR frames and `timestamp = UnixEpochSeconds`.
   - Send kind 0 right before every keyframe (and on start / size change).
   - **Recommended:** Handle **kind 44 `KEYFRAME_REQUEST`** by emitting an immediate IDR (re-encoding last frame if static).
8. **Handle kind 9 `VIEWPORT`:** Validate `width`/`height` in `1..16384` and optional `scale` in `0.25..4.0`. When streaming a window and `scale != null`, resize window to `(round(width / scale), round(height / scale))` logical DIPs (skip if within 2 DIPs; restore original size when `scale == null`, source changes, or disconnect) and restart capture/encoder with new kind 0 + keyframe.
9. **Handle kind 8 `INPUT`:** Map normalized `(x, y)` clamped to `[0, 1]` and `[min, max - 1px]` of streamed source rect:
   - `pointer`: move / leftDown / leftUp / rightDown / rightUp.
   - `scroll`: scale `dx * rect.width`, `dy * rect.height`, accumulate fractional remainder, remember natural sign (`dy > 0` = scroll up; negate `dx` for Windows `MOUSEEVENTF_HWHEEL`).
   - `text`: `\n`/`\r`/`\r\n` → Enter, `\t` → Tab, `\u0008` → Backspace, else Unicode `SendInput` with no modifiers.
   - `key`: map USB HID usage `0x04..0xE7` + modifier bits (`1<<17..1<<20`); release all held keys on client disconnect.

### 9.3 What Android Does If the Host Never Sends (or Ignores) Each Message

| Kind | Message | Needed for v1? | What the Android Client Does If Host Never Sends / Ignores It | Source |
|---|---|---|---|---|
| `0` | `PARAMETER_SETS` | **REQUIRED** | `VideoDecoder.onFrame` drops every frame while `sets == null`; screen stays permanently black. | `AND/video/VideoDecoder.kt:106` |
| `1` | `FRAME` | **REQUIRED** | No video renders (`Streaming` UI shows black panel). | `AND/video/VideoDecoder.kt:105-123` |
| `2` | `WINDOW_LIST` | **REQUIRED** | **Disconnects after 10 s** with `"no window list in 10 s"` and stays in `Connecting` / reconnect loop! | `AND/client/SillClient.kt:399-401` |
| `3` | `THUMBNAIL` | **REQUIRED (v1 goal)** | Window switcher tiles show solid placeholder cards with title/app name instead of preview images. | `AND/client/SillClient.kt:598-601` |
| `4` | `APP_ICON` | Optional | Window switcher and app rows render cleanly without app icons. | `AND/client/SillClient.kt:602-605` |
| `5` | `APP_LIST` | Optional | "All apps" section in Apps drawer stays empty; Android never sends kind 7 `LAUNCH_APP`. | `AND/client/SillClient.kt:681` |
| `6` | `SELECT_SOURCE` | **REQUIRED** | Tapping a window or Desktop in switcher does nothing; Android auto-sends `{"desktop":{}}` every 10 s while `active == None`. | `AND/client/SillClient.kt:740-758,939-944` |
| `7` | `LAUNCH_APP` | Optional | Never sent if kind 5 `APP_LIST` is not sent; if sent and ignored, nothing happens. | `AND/client/SillClient.kt:946-952` |
| `8` | `INPUT` | **REQUIRED** | Taps, drags, scrolls, typing, and keys have no effect on host. | `AND/client/SillClient.kt:1032-1100` |
| `9` | `VIEWPORT` | **REQUIRED (resize)** | Host window stays at its original size; `Aa` slider in UI still moves but produces no resize. | `AND/client/SillClient.kt:960-994` |
| `10`/`11` | `PING` / `PONG` | **REQUIRED** | Without `PONG` (or any other host traffic), Android **drops the session after 6 s** (`"connection silent for 6 s"`); RTT stats show `-1`. | `AND/net/Session.kt:176-182,197-199` |
| `12` | `CLIENT_STATS` | Optional (ignore) | Client sends once/sec regardless; ignoring has zero effect on client. | `AND/net/Session.kt:222-225` |
| `13` | `TICK` | Optional | Zero functional impact; `PONG` every 250 ms already satisfies the 6 s silence check (only slight Wi-Fi radio wake latency difference on idle frames). | `AND/net/Session.kt:183,196-199` |
| `14` | `CURSOR_SHAPE` | Optional | Android renders its built-in default pointer arrow in trackpad mode. | `AND/client/SillClient.kt:606-609` |
| `15` | `WINDOW_COMMAND` | Optional (ignore) | Long-pressing a window tile's Close/Minimize/Full Screen action silently does nothing. | `AND/client/SillClient.kt:954-958` |
| `16` | `HOST_SETTINGS` | Recommended | `hasSettings` stays `false`: Android hides host streaming controls in Settings panel, never sends kind 17, **assumes `thisConnectionAway = true`** (caps `wantedFps` at 60), and cannot auto-request `captureScale = 1.0` if video exceeds decoder max size. | `AND/client/SillClient.kt:781,916-925,974`, `AND/client/SettingsLedger.kt:38` |
| `17` | `CHANGE_SETTINGS` | Conditional | Never sent if kind 16 is never sent. If kind 16 *is* sent and kind 17 is ignored, Android reverts the control after `max(4 s, 4×rtt)` and shows `"<name> didn’t answer. Try again."` | `AND/client/SillClient.kt:660,1019` |
| `18` | `MAC_INFO` | Optional | Android keeps the `name`, `remotePort`, and `typedAddresses` / link addresses saved at pairing time; host IP changes won't auto-sync. | `AND/client/SillClient.kt:793-812` |
| `19`/`20` | `PAIR_REQUEST` / `PAIR_RESULT` | **REQUIRED** | Pairing cannot complete (times out after 15 s or fails on close). | `AND/net/Pairer.kt:117-130` |
| `21` | `PAIRING_WANTED` | Optional (ignore) | Never sent by Android. | `AND/protocol/Wire.kt:39` |
| `22` | `GOODBYE` | Optional | On plain TCP close, Android treats it as an unexpected drop and auto-reconnects; without `"removed"`, a revoked device will keep retrying until TLS handshake fails. | `AND/client/SillClient.kt:632,666-676` |
| `23` | `HELLO` | Optional (ignore) | Client always sends it first; ignoring it has zero effect on client. | `AND/net/Session.kt:75` |
| `24`/`25`/`27` | Menus (`MAC_MENU`, `PRESS`, `FETCH`) | Optional (ignore) | Android sends one `FETCH_MENU` (`{"token":1}`) on first `WINDOW_LIST`; if host never sends kind 24, `hasMenus` remains `false`, menu UI stays hidden, and kind 25 is never sent. | `AND/client/SillClient.kt:694,733-734` |
| `26` | `MAC_POINTER` | Optional | Android simply never displays remote/host-driven pointer motion; client's own touch/trackpad pointer works normally. | `AND/client/SillClient.kt:610-614,814-819` |
| `28` | `GESTURE` | Optional (ignore) | Never sent if `WindowList.gestures` is omitted/`0`. | `AND/client/SillClient.kt:1105` |
| `32` | `CLIPBOARD` | Optional (ignore) | Never sent if `WindowList.clipboard` is omitted/`0`; clipboard UI hidden. | `AND/client/SillClient.kt:760` |
| `43` | `AUDIO` | Optional | Silent stream; if `settings.sendAudio` is omitted (`null`), Android shows Send Audio off and disabled. | `AND/protocol/Payloads.kt:234`, `AND/client/SettingsLedger.kt:51` |
| `44` | `KEYFRAME_REQUEST` | Recommended | If ignored, Android retries at 2 s → 4 s → 8 s → 16 s → 32 s intervals whenever its decoder is interrupted; picture remains blank until host sends its next natural keyframe. | `AND/client/KeyframeRecovery.kt:34,57-84` |
| `47` | `NEXT_DISPLAY` | Optional (ignore) | Never sent if `WindowList.desktopDisplays` is omitted/`< 2`. | `AND/client/SillClient.kt:931` |
| `64` | `TEXT_FOCUS` | Optional | Android never auto-shows/hides soft keyboard based on host focus; user toggles keyboard manually. | `AND/client/SillClient.kt:687` |
