//! Bluetooth Mesh access-layer codec: network / transport / access layers.
//!
//! Scope is deliberately narrow: unsegmented access messages plus segmented
//! reassembly metadata, AES-CCM on both layers, PECB obfuscation. Everything
//! here is pure and covered by tests built on the Mesh Profile test vectors
//! (as encoded in BlueZ `unit/test-mesh-crypto.c`).

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use ccm::aead::{Aead, Payload};
use ccm::consts::{U4, U8, U13};
use ccm::{Ccm, Nonce};

pub type Key = [u8; 16];

type Ccm4 = Ccm<Aes128, U4, U13>;
type Ccm8 = Ccm<Aes128, U8, U13>;

// ---------- primitives ----------

fn aes_block(key: &Key, block: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new(block_key(key));
    let mut value = *block;
    cipher.encrypt_block((&mut value).into());
    value
}

fn block_key(key: &Key) -> &aes::cipher::generic_array::GenericArray<u8, aes::cipher::consts::U16> {
    aes::cipher::generic_array::GenericArray::from_slice(key)
}

pub fn aes_cmac(key: &Key, msg: &[u8]) -> Key {
    use cmac::Mac;
    let mut mac = <cmac::Cmac<Aes128> as cmac::Mac>::new_from_slice(key).expect("cmac key size");
    mac.update(msg);
    let out = mac.finalize().into_bytes();
    let mut value = [0u8; 16];
    value.copy_from_slice(&out);
    value
}

/// `s1(info)` = AES-CMAC with an all-zero key.
pub fn s1(info: &[u8]) -> Key {
    aes_cmac(&[0u8; 16], info)
}

// ---------- key derivation ----------

pub struct NetKeys {
    pub nid: u8,
    pub encryption: Key,
    pub privacy: Key,
}

/// `k2`: NID, EncryptionKey, PrivacyKey from the network key.
pub fn k2(net_key: &Key, p: &[u8]) -> NetKeys {
    let t = aes_cmac(&s1(b"smk2"), net_key);

    let mut stage = Vec::with_capacity(p.len() + 1);
    stage.extend_from_slice(p);
    stage.push(0x01);
    let t1 = aes_cmac(&t, &stage);

    let mut stage = Vec::with_capacity(p.len() + 17);
    stage.extend_from_slice(&t1);
    stage.extend_from_slice(p);
    stage.push(0x02);
    let encryption = aes_cmac(&t, &stage);

    let mut stage = Vec::with_capacity(p.len() + 17);
    stage.extend_from_slice(&encryption);
    stage.extend_from_slice(p);
    stage.push(0x03);
    let privacy = aes_cmac(&t, &stage);

    NetKeys {
        nid: t1[15] & 0x7F,
        encryption,
        privacy,
    }
}

/// `k3`: the 8-byte network id that a provisioned device advertises.
pub fn k3(net_key: &Key) -> [u8; 8] {
    let t = aes_cmac(&s1(b"smk3"), net_key);
    let out = aes_cmac(&t, b"id64\x01");
    let mut id = [0u8; 8];
    id.copy_from_slice(&out[8..16]);
    id
}

/// `k4`: application key identifier carried in the transport header.
pub fn k4(app_key: &Key) -> u8 {
    let t = aes_cmac(&s1(b"smk4"), app_key);
    aes_cmac(&t, b"id6\x01")[15] & 0x3F
}

pub fn beacon_key(net_key: &Key) -> Key {
    let t = aes_cmac(&s1(b"nkbk"), net_key);
    aes_cmac(&t, b"id128\x01")
}

// ---------- nonces and obfuscation ----------

pub fn net_nonce(ctl: bool, ttl: u8, seq: u32, src: u16, iv_index: u32) -> [u8; 13] {
    let mut nonce = [0u8; 13];
    nonce[1] = (ttl & 0x7F) | if ctl { 0x80 } else { 0x00 };
    nonce[2..5].copy_from_slice(&seq.to_be_bytes()[1..4]);
    nonce[5..7].copy_from_slice(&src.to_be_bytes());
    nonce[9..13].copy_from_slice(&iv_index.to_be_bytes());
    nonce
}

fn access_nonce(kind: u8, seq: u32, src: u16, dst: u16, iv_index: u32) -> [u8; 13] {
    let mut nonce = [0u8; 13];
    nonce[0] = kind;
    nonce[2..5].copy_from_slice(&seq.to_be_bytes()[1..4]);
    nonce[5..7].copy_from_slice(&src.to_be_bytes());
    nonce[7..9].copy_from_slice(&dst.to_be_bytes());
    nonce[9..13].copy_from_slice(&iv_index.to_be_bytes());
    nonce
}

pub fn app_nonce(seq: u32, src: u16, dst: u16, iv_index: u32) -> [u8; 13] {
    access_nonce(0x01, seq, src, dst, iv_index)
}

pub fn dev_nonce(seq: u32, src: u16, dst: u16, iv_index: u32) -> [u8; 13] {
    access_nonce(0x02, seq, src, dst, iv_index)
}

/// Privacy counter block used to obfuscate the network header.
pub fn pecb(privacy_key: &Key, iv_index: u32, payload7: &[u8]) -> [u8; 16] {
    let mut counter = [0u8; 16];
    counter[5..9].copy_from_slice(&iv_index.to_be_bytes());
    counter[9..16].copy_from_slice(&payload7[..7]);
    aes_block(privacy_key, &counter)
}

// ---------- AES-CCM ----------

fn ccm4_encrypt(key: &Key, nonce: &[u8; 13], msg: &[u8], aad: &[u8]) -> Vec<u8> {
    Ccm4::new(block_key(key))
        .encrypt(Nonce::from_slice(nonce), Payload { msg, aad })
        .expect("ccm4 encrypt")
}

fn ccm4_decrypt(key: &Key, nonce: &[u8; 13], cipher: &[u8]) -> Option<Vec<u8>> {
    Ccm4::new(block_key(key))
        .decrypt(Nonce::from_slice(nonce), Payload { msg: cipher, aad: &[] })
        .ok()
}

fn ccm8_decrypt(key: &Key, nonce: &[u8; 13], cipher: &[u8]) -> Option<Vec<u8>> {
    Ccm8::new(block_key(key))
        .decrypt(Nonce::from_slice(nonce), Payload { msg: cipher, aad: &[] })
        .ok()
}

fn ccm8_encrypt(key: &Key, nonce: &[u8; 13], msg: &[u8]) -> Vec<u8> {
    Ccm8::new(block_key(key))
        .encrypt(Nonce::from_slice(nonce), Payload { msg, aad: &[] })
        .expect("ccm8 encrypt")
}

// ---------- packet building ----------

pub struct AccessMessage<'a> {
    pub net_key: &'a Key,
    pub key: &'a Key,
    pub seq: u32,
    pub src: u16,
    pub dst: u16,
    pub ttl: u8,
    pub iv_index: u32,
    /// true: application key (AID goes into the transport header).
    /// false: device key (AID must be 0).
    pub app_key: bool,
    pub aad: Option<&'a [u8]>,
}

fn seal_transport(
    message: &AccessMessage,
    nonce: [u8; 13],
    aid: u8,
    access_payload: &[u8],
) -> Vec<u8> {
    let aad = message.aad.unwrap_or(&[]);
    let app_cipher = ccm4_encrypt(message.key, &nonce, access_payload, aad);

    let mut transport = Vec::with_capacity(1 + app_cipher.len());
    transport.push(aid);
    transport.extend_from_slice(&app_cipher);
    transport
}

/// Builds a complete network PDU carrying one unsegmented access message.
pub fn build_access(message: &AccessMessage, access_payload: &[u8]) -> Vec<u8> {
    let keys = k2(message.net_key, b"\x00");
    let (aid, nonce) = if message.app_key {
        (
            k4(message.key) | 0x40,
            app_nonce(message.seq, message.src, message.dst, message.iv_index),
        )
    } else {
        (
            0,
            dev_nonce(message.seq, message.src, message.dst, message.iv_index),
        )
    };

    let transport = seal_transport(message, nonce, aid, access_payload);

    let mut body = Vec::with_capacity(2 + transport.len());
    body.extend_from_slice(&message.dst.to_be_bytes());
    body.extend_from_slice(&transport);

    let net_nonce = net_nonce(false, message.ttl, message.seq, message.src, message.iv_index);
    let net_cipher = ccm4_encrypt(&keys.encryption, &net_nonce, &body, &[]);

    let mut packet = Vec::with_capacity(7 + net_cipher.len());
    packet.push(((message.iv_index & 0x01) as u8) << 7 | keys.nid);
    packet.push(message.ttl & 0x7F);
    packet.extend_from_slice(&message.seq.to_be_bytes()[1..4]);
    packet.extend_from_slice(&message.src.to_be_bytes());
    packet.extend_from_slice(&net_cipher);

    let obfuscation = pecb(&keys.privacy, message.iv_index, &packet[7..14]);
    for (index, mask) in obfuscation.iter().take(6).enumerate() {
        packet[1 + index] ^= mask;
    }
    packet
}

/// Builds a Proxy Configuration PDU (a CTL network PDU to `0x0000`).
///
/// The fixture's Mesh Proxy keeps a filter list and forwards only PDUs whose
/// source is on it. Amaran Desktop installs that list itself right after
/// connecting (`set_proxy_filter` -> Set Filter Type -> Add Addresses, see
/// `ConfigService.set_proxy_filter` in the desktop bundle); a client that skips
/// it never sees its own replies. Measured 2026-11-29, ADR 0006.
pub fn build_proxy_config(message: &AccessMessage, payload: &[u8]) -> Vec<u8> {
    let keys = k2(message.net_key, b"\x00");

    // CTL transport: no AID, SAR=0, SEQAUTH=0 -> single octet 0x00.
    let mut body = Vec::with_capacity(3 + payload.len() + 4);
    body.extend_from_slice(&0u16.to_be_bytes());
    body.push(0x00);
    body.extend_from_slice(payload);

    let nonce = net_nonce(true, message.ttl, message.seq, message.src, message.iv_index);
    let net_cipher = ccm8_encrypt(&keys.encryption, &nonce, &body);

    let mut packet = Vec::with_capacity(7 + net_cipher.len());
    packet.push(((message.iv_index & 0x01) as u8) << 7 | keys.nid);
    packet.push(0x80 | (message.ttl & 0x7F));
    packet.extend_from_slice(&message.seq.to_be_bytes()[1..4]);
    packet.extend_from_slice(&message.src.to_be_bytes());
    packet.extend_from_slice(&net_cipher);

    let obfuscation = pecb(&keys.privacy, message.iv_index, &packet[7..14]);
    for (index, mask) in obfuscation.iter().take(6).enumerate() {
        packet[1 + index] ^= mask;
    }
    packet
}

/// The Proxy filter opcodes this client needs.
pub mod proxy_filter {
    /// Set Filter Type (CTL directive).
    pub const SET_TYPE: u8 = 0x00;
    /// Add Addresses to Filter List.
    pub const ADD_ADDRESSES: u8 = 0x01;
    pub const REMOVE_ADDRESSES: u8 = 0x02;
    /// Whitelist: forward only the listed sources.
    pub const TYPE_WHITELIST: u8 = 0x00;
    pub const TYPE_BLACKLIST: u8 = 0x01;

    pub fn set_type(filter_type: u8) -> Vec<u8> {
        vec![SET_TYPE, filter_type]
    }

    pub fn add_addresses(addresses: &[u16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + addresses.len() * 2);
        out.push(ADD_ADDRESSES);
        for address in addresses {
            out.extend_from_slice(&address.to_be_bytes());
        }
        out
    }
}

/// Vendor (Telink) access layer, recovered from the desktop bundle.
///
/// Amaran Desktop does not drive the output through Generic Level/OnOff: it
/// sends raw Telink payloads in a vendor model (`ControlService.set_brightness`
/// -> `encode_brightness_packet` -> `send_raw_telink_payload`). The fixture
/// acknowledges Generic gets/sets but keeps its output off, because the
/// operator (`LightModeCCT`: type/gm/cct/intensity/sleep) lives in this layer.
///
/// Recovered constants (Nuitka string table, `mesh_sdk.services.telink`):
/// BRIGHTNESS = 6, SLEEP = 7, DIMMING_CURVE = 8. The payload shape is
/// `[reserve, op]` for sleep and `[intensity, reserve, BRIGHTNESS]` for
/// brightness, where `reserve` is a SINGLE octet and the trailing constant is a
/// second octet of the same field — see `ADR 0007`.
pub mod vendor {
    /// Command ids recovered from the bundle.
    pub const BRIGHTNESS: u8 = 6;
    pub const SLEEP: u8 = 7;
    pub const DIMMING_CURVE: u8 = 8;

    /// Telink access opcode base; the vendor model wraps our payload after it.
    pub const BASE_ACCESS_OPCODE: u8 = 0xd0;

    /// Company Identifier (Aputure); little-endian on the wire: `11 02`.
    pub const COMPANY_ID: u16 = 0x0211;

    /// 6-bit selector inside the 3-octet vendor opcode block.
    ///
    /// `0xD0` = `0b1101_0000`: marker `0b11` plus selector `0x10`, so the
    /// selector is whatever the bundle's base opcode leaves in its low bits.
    /// Selector the fixture actually answers on, found by sweeping all 64.
    ///
    /// Only `0x02` produced a vendor status (`c4 11 02 00`); every other value
    /// left the lamp silent. The bundle's `0xD0` base was a wrong reading of
    /// the Telink header, kept below for reference only.
    pub const VENDOR_SELECTOR: u16 = 0x02;

    /// Full access payload for the vendor model: 3-octet opcode, then the
    /// command body (Mesh Model 3.7.3.1, Table 3.43):
    /// `[0xC0 | (selector & 0x3F)][company_lo][company_hi][command..]`.
    ///
    /// A payload without this prefix is a SIG message, which is why the fixture
    /// ignored the raw Telink bytes the bridge used to send.
    pub fn access_payload(vendor_opcode: u16, command: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(3 + command.len());
        out.push(0xC0 | ((vendor_opcode & 0x3F) as u8));
        out.extend_from_slice(&COMPANY_ID.to_le_bytes());
        out.extend_from_slice(command);
        out
    }

    /// Telink address field: `netkey_index` -1 marks "local/bound key".
    pub const NETKEY_INDEX_LOCAL: u16 = 0xFFFF;

    /// Sleep/power write: `[0x00, SLEEP, state]`.
    pub fn sleep_packet(on: bool) -> Vec<u8> {
        vec![0x00, SLEEP, u8::from(!on)]
    }

    /// Brightness write: `[intensity_lo, intensity_hi, BRIGHTNESS]`,
    /// level scaled 0..1000 as the vendor UI does.
    pub fn brightness_packet(level: u16) -> Vec<u8> {
        let value = level.min(1000);
        vec![(value & 0xFF) as u8, (value >> 8) as u8, BRIGHTNESS]
    }

    /// Decodes a vendor access payload by its command id.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum VendorStatus {
        Brightness(u16),
        Sleep(bool),
        Other(u8, Vec<u8>),
    }

    pub fn parse_status(payload: &[u8]) -> VendorStatus {
        let id = match payload.last() {
            Some(id) => *id,
            None => return VendorStatus::Other(0, payload.to_vec()),
        };
        match id {
            BRIGHTNESS if payload.len() >= 2 => {
                VendorStatus::Brightness(u16::from_le_bytes([payload[0], payload[1]]))
            }
            SLEEP if payload.len() >= 2 => VendorStatus::Sleep(payload[1] == 0),
            other => VendorStatus::Other(other, payload.to_vec()),
        }
    }
}

/// Telink proprietary control layer, access opcode `0x26`.
///
/// The fixture acknowledges the SIG Generic OnOff and Light Lightness models but
/// never gates its emitter from them: `OnOff SET off` is answered with
/// `present = 0` while the LED stays lit (measured 2026-11-29). Every physical
/// control rides this 10-byte packed payload instead, where the first octet is a
/// modulo-256 checksum of the remaining nine.
pub mod telink {
    /// Access opcode carrying every physical control.
    pub const ACCESS_OPCODE: u8 = 0x26;

    /// Second access opcode the reference decoders accept for a status answer
    /// (`theontho/amaran-cli`, `wesbos/amaran-BLE-control`). The fixture has
    /// never answered on it (2026-12-01 readback evidence), so it is only ever
    /// recognised as an inbound marker, never sent.
    pub const ACCESS_OPCODE_ALT: u8 = 0x27;

    /// `cmd_type` octets; the top bit is set on outbound commands.
    pub const CMD_ONOFF: u8 = 0x8C;
    pub const CMD_BRIGHTNESS: u8 = 0x8F;
    pub const CMD_STATUS_REQUEST: u8 = 0x0E;

    /// Intensity scale on the wire. Tenths of a percent by protocol, quantized
    /// to whole percent by these models.
    pub const INTENSITY_MAX: u16 = 1000;

    /// One whole-percent bucket. A requested value that is not already on that
    /// grid may come back one bucket off.
    pub const QUANTIZATION_STEP: u16 = 10;

    /// Packs `low64` and `high16` little-endian and prepends the checksum.
    fn packet(low64: u64, high16: u16) -> [u8; 10] {
        let mut bytes = [0u8; 10];
        bytes[..8].copy_from_slice(&low64.to_le_bytes());
        bytes[8..].copy_from_slice(&high16.to_le_bytes());
        bytes[0] = 0;
        bytes[0] = bytes
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        bytes
    }

    /// On/off write: the flag is the low bit of the `cmd_type` field.
    pub fn on_off(on: bool) -> [u8; 10] {
        let flag = u16::from(on as u8);
        packet(0, (u16::from(CMD_ONOFF)) << 8 | flag)
    }

    /// Brightness write, intensity scaled 0..1000: the low two bits ride in the
    /// top of `low64`, the remaining eight in the low octet of `high16`.
    pub fn brightness(intensity: u16) -> [u8; 10] {
        let value = intensity.min(1000);
        let low64 = u64::from(value & 0x03) << 62;
        let high16 = (u16::from(CMD_BRIGHTNESS)) << 8 | ((value >> 2) & 0xFF);
        packet(low64, high16)
    }

    /// Status request: `cmd_type` only, no value.
    pub fn status_request() -> [u8; 10] {
        packet(0, (u16::from(CMD_STATUS_REQUEST)) << 8)
    }

    /// Full access payload: opcode `0x26` followed by the packed packet.
    pub fn access_payload(packet: &[u8; 10]) -> Vec<u8> {
        let mut out = Vec::with_capacity(11);
        out.push(ACCESS_OPCODE);
        out.extend_from_slice(packet);
        out
    }

    /// The 10-byte packet of a Telink status, or `None` for every other access
    /// payload.
    ///
    /// Only the access opcode and the exact length separate a Telink status from
    /// the SIG statuses (`82 08 …`) the same lamp also sends. A truncated frame
    /// is not a smaller status: it is not one at all.
    pub fn status_packet(access: &[u8]) -> Option<&[u8]> {
        match access.first() {
            Some(&ACCESS_OPCODE) | Some(&ACCESS_OPCODE_ALT) if access.len() == 11 => {
                Some(&access[1..])
            }
            _ => None,
        }
    }

    /// Which operator mode a status reports: colour temperature or HSI.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Mode {
        Cct,
        Hsi,
    }

    /// Operator state carried by a Telink status.
    ///
    /// The **awake** flag is bit 8, i.e. bit 0 of `p[1]`. In a *command* the
    /// power flag lives in bit 0 of the `cmd_type` octet (`p[8]`, `0x8C` frame)
    /// instead. Same meaning, different position: the two directions must not
    /// share an accessor.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct State {
        pub awake: bool,
        pub mode: Mode,
        /// 0..=1000; independent of `awake` (0 is "awake with LEDs dark").
        pub intensity: u16,
        /// CCT mode only, in kelvin (the wire carries tens of kelvin).
        pub cct_kelvin: Option<u16>,
        /// CCT mode only, G/M index 10 = neutral, reported as -10..=10.
        pub gm: Option<i16>,
    }

    /// Why a status packet was rejected. There is no "best effort" decoding:
    /// a frame that does not check out must not become a number.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DecodeError {
        Length(usize),
        Checksum { found: u8, expected: u8 },
        UnknownMode(u8),
        /// Bit 42 (the next-generation CCT-range flag) is set. The two
        /// reference decoders disagree on what follows it: `amaran-cli` refuses
        /// the frame, `amaran-BLE-control` reads the CCT field as
        /// `kelvin / 10 + 1000`. Amaran Verge #1 declares no CCT extension, so
        /// the frame is rejected rather than guessed with either rule.
        ExtendedCct,
        IntensityOutOfRange(u16),
    }

    impl std::fmt::Display for DecodeError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                DecodeError::Length(len) => {
                    write!(f, "Telink status is {len} octets, expected 10")
                }
                DecodeError::Checksum { found, expected } => write!(
                    f,
                    "Telink status checksum {found:#04x}, expected {expected:#04x}"
                ),
                DecodeError::UnknownMode(mode) => {
                    write!(f, "Telink status mode {mode:#04x} is neither CCT nor HSI")
                }
                DecodeError::ExtendedCct => write!(
                    f,
                    "Telink status sets bit 42 (extended CCT range), which this profile does not \
                     declare"
                ),
                DecodeError::IntensityOutOfRange(value) => {
                    write!(f, "Telink status intensity {value} is outside 0..=1000")
                }
            }
        }
    }

    /// Decodes the 10-byte packed status (checksum first).
    ///
    /// Layout cross-checked against three independent decoders
    /// (`amaran-cli/src/ble/telink.ts`, `amaran-BLE-control/src/telink.ts` and
    /// its ESP32 `telink.c`); see the 2026-12-01 readback evidence. Everything
    /// is little-endian: `low64 = p[0..8]`, `high16 = p[8] | p[9] << 8`.
    pub fn decode_state(packet: &[u8]) -> Result<State, DecodeError> {
        if packet.len() != 10 {
            return Err(DecodeError::Length(packet.len()));
        }
        let expected = packet[1..]
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        if packet[0] != expected {
            return Err(DecodeError::Checksum {
                found: packet[0],
                expected,
            });
        }

        let low64 = u64::from_le_bytes(packet[..8].try_into().expect("8 octets"));
        let high16 = u16::from(packet[8]) | (u16::from(packet[9]) << 8);
        let mode = match packet[9] & 0x7F {
            0x02 => Mode::Cct,
            0x01 => Mode::Hsi,
            other => return Err(DecodeError::UnknownMode(other)),
        };
        let awake = packet[1] & 0x01 == 1;

        let (intensity, cct_kelvin, gm) = match mode {
            Mode::Cct => {
                if (low64 >> 42) & 0x01 == 1 {
                    return Err(DecodeError::ExtendedCct);
                }
                // The low two bits ride at the top of low64; the rest in high16.
                let value = ((u32::from(high16) << 2) | ((low64 >> 62) & 0x03) as u32) & 0x3FF;
                let cct = ((low64 >> 52) & 0x3FF) as u16 * 10;
                let gm = ((low64 >> 45) & 0x7F) as i16 - 10;
                (value, Some(cct), Some(gm))
            }
            Mode::Hsi => {
                let value = (u32::from(packet[8]) << 2) | (u32::from(packet[7] >> 6) & 0x03);
                (value, None, None)
            }
        };
        // Masked to ten bits above, so `u16` cannot truncate anything.
        let intensity = intensity as u16;
        if intensity > INTENSITY_MAX {
            return Err(DecodeError::IntensityOutOfRange(intensity));
        }

        Ok(State {
            awake,
            mode,
            intensity,
            cct_kelvin,
            gm,
        })
    }

    /// Whether a reported intensity is the level we asked for.
    ///
    /// These models quantize to whole percent, so a request between two buckets
    /// may come back one bucket off; anything further is a mismatch. Zero is
    /// exact — it is the one value that also means "awake with LEDs dark", and
    /// confirming it from a neighbour would turn a dark lamp into a lit one.
    pub fn readback_matches(reported: u16, requested: u16) -> bool {
        if requested == 0 {
            return reported == 0;
        }
        if reported > INTENSITY_MAX || requested > INTENSITY_MAX {
            return false;
        }
        reported.abs_diff(requested) < QUANTIZATION_STEP
    }
}

// ---------- packet parsing ----------

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    TooShort,
    NidMismatch { packet: u8, key: u8 },
    Decrypt,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::TooShort => write!(f, "network PDU too short"),
            ParseError::NidMismatch { packet, key } => {
                write!(f, "NID mismatch: packet {packet:#04x}, key {key:#04x}")
            }
            ParseError::Decrypt => write!(f, "network decryption failed"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NetworkPdu {
    pub ctl: bool,
    pub ttl: u8,
    pub seq: u32,
    pub src: u16,
    pub dst: u16,
    pub transport: Vec<u8>,
}

pub fn parse_network(net_key: &Key, pdu: &[u8], iv_index: u32) -> Result<NetworkPdu, ParseError> {
    if pdu.len() < 14 {
        return Err(ParseError::TooShort);
    }
    let keys = k2(net_key, b"\x00");
    let packet_nid = pdu[0] & 0x7F;
    if packet_nid != keys.nid {
        return Err(ParseError::NidMismatch {
            packet: packet_nid,
            key: keys.nid,
        });
    }

    let mut packet = pdu.to_vec();
    let obfuscation = pecb(&keys.privacy, iv_index, &packet[7..14]);
    for (index, mask) in obfuscation.iter().take(6).enumerate() {
        packet[1 + index] ^= mask;
    }

    let ctl = packet[1] & 0x80 != 0;
    let ttl = packet[1] & 0x7F;
    let seq = u32::from_be_bytes([0, packet[2], packet[3], packet[4]]);
    let src = u16::from_be_bytes([packet[5], packet[6]]);

    let nonce = net_nonce(ctl, ttl, seq, src, iv_index);
    let cipher = &packet[7..];
    let body = if ctl {
        ccm8_decrypt(&keys.encryption, &nonce, cipher)
    } else {
        ccm4_decrypt(&keys.encryption, &nonce, cipher)
    }
    .ok_or(ParseError::Decrypt)?;

    if body.len() < 2 {
        return Err(ParseError::TooShort);
    }
    Ok(NetworkPdu {
        ctl,
        ttl,
        seq,
        src,
        dst: u16::from_be_bytes([body[0], body[1]]),
        transport: body[2..].to_vec(),
    })
}

/// Whether `address` is a single node's unicast address (`0x0001..=0x7FFF`).
///
/// Every other 16-bit value addresses something else: `0x0000` is unassigned,
/// `0x8000..=0xBFFF` is a virtual label, `0xC000..=0xFEFF` a group and
/// `0xFF00..=0xFFFF` the fixed group labels (all-nodes, all-relays,
/// all-proxies, all-friends). A frame sent to one of those cannot be confirmed
/// by the readback of one lamp, so a caller that promises a confirmed write has
/// to refuse it instead of sending.
pub fn is_unicast_address(address: u16) -> bool {
    (0x0001..=0x7FFF).contains(&address)
}

/// Wrap-aware ordering of the 24-bit access sequence numbers a node stamps on
/// every frame.
///
/// A retransmitted packet keeps its original number, so `candidate == baseline`
/// is not newer: confirmation logic must skip it instead of treating a repeat as
/// a fresh answer.
pub fn seq_is_newer(candidate: u32, baseline: u32) -> bool {
    let distance = candidate.wrapping_sub(baseline) & 0x00FF_FFFF;
    distance != 0 && distance < 0x0080_0000
}

#[derive(Debug, Clone)]
pub struct Transport {
    pub segmented: bool,
    pub app_key: bool,
    pub aid: u8,
    pub seq_zero: Option<u32>,
    pub seg_o: u8,
    pub seg_n: u8,
    pub payload: Vec<u8>,
}

pub fn parse_transport(transport: &[u8]) -> Option<Transport> {
    let first = *transport.first()?;
    let segmented = first & 0x80 != 0;
    if !segmented {
        return Some(Transport {
            segmented: false,
            app_key: first & 0x40 != 0,
            aid: first & 0x3F,
            seq_zero: None,
            seg_o: 0,
            seg_n: 0,
            payload: transport.get(1..)?.to_vec(),
        });
    }
    if transport.len() < 5 {
        return None;
    }
    Some(Transport {
        segmented: true,
        app_key: first & 0x40 != 0,
        aid: first & 0x3F,
        seq_zero: Some((u32::from(transport[1] & 0x7F) << 6) | u32::from(transport[2] >> 2)),
        seg_o: ((transport[2] & 0x03) << 3) | (transport[3] >> 5),
        seg_n: transport[3] & 0x1F,
        payload: transport[4..].to_vec(),
    })
}

pub fn decrypt_access(
    key: &Key,
    cipher: &[u8],
    seq: u32,
    src: u16,
    dst: u16,
    iv_index: u32,
    device_key: bool,
) -> Option<Vec<u8>> {
    let nonce = if device_key {
        dev_nonce(seq, src, dst, iv_index)
    } else {
        app_nonce(seq, src, dst, iv_index)
    };
    ccm4_decrypt(key, &nonce, cipher)
}

// ---------- configuration model messages ----------

/// Config AppKey Add. Opcode 0x8000 is the first entry of the Configuration
/// model opcode block; the answer must be AppKey Status (0x8005), which the
/// provisioning flow checks before trusting it.
pub fn config_appkey_add(net_index: u16, app_index: u16, app_key: &Key) -> Vec<u8> {
    let mut out = Vec::with_capacity(23);
    out.extend_from_slice(&[0x80, 0x00]);
    out.extend_from_slice(&(net_index & 0x0FFF).to_le_bytes());
    out.extend_from_slice(&(app_index & 0x0FFF).to_le_bytes());
    out.extend_from_slice(app_key);
    out.push(0x00); // key refresh phase / update flag
    out
}

/// Config Model App Bind (Mesh Profile 4.3.2.43, opcode 0x803D).
///
/// 0x801D is Model App **Unbind**. The binary sent Unbind and then expected a
/// Bind Status, so the application key never reached the vendor model and any
/// vendor message was dropped before it could be decrypted.
pub fn config_model_app_bind(element: u16, app_index: u16, model_id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.extend_from_slice(&[0x80, 0x3D]);
    out.extend_from_slice(&element.to_le_bytes());
    out.extend_from_slice(&(app_index & 0x0FFF).to_le_bytes());
    out.extend_from_slice(&model_id.to_le_bytes());
    out
}

/// Config Vendor Model App Bind for a 32-bit model identifier
/// (Mesh Profile 4.3.2.46, opcode 0x8044): element, app index, Company ID,
/// Model ID — both little-endian.
pub fn config_vendor_model_app_bind(
    element: u16,
    app_index: u16,
    company_id: u16,
    model_id: u16,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    out.extend_from_slice(&[0x80, 0x44]);
    out.extend_from_slice(&element.to_le_bytes());
    out.extend_from_slice(&(app_index & 0x0FFF).to_le_bytes());
    out.extend_from_slice(&company_id.to_le_bytes());
    out.extend_from_slice(&model_id.to_le_bytes());
    out
}

#[derive(Debug, Clone)]
pub struct Beacon {    pub flags: u8,
    pub network_id: [u8; 8],
    pub iv_index: u32,
    pub cmac_ok: bool,
    pub network_id_matches: bool,
}

/// Parses a secure network beacon: `[0x01][flags][net_id 8][iv 4][cmac 8]`.
pub fn parse_beacon(beacon: &[u8], net_key: &Key) -> Option<Beacon> {
    if beacon.len() < 22 || beacon[0] != 0x01 {
        return None;
    }
    let mut network_id = [0u8; 8];
    network_id.copy_from_slice(&beacon[2..10]);
    let iv_bytes = &beacon[10..14];
    let mut authenticated = Vec::with_capacity(13);
    authenticated.push(beacon[1]);
    authenticated.extend_from_slice(&network_id);
    authenticated.extend_from_slice(iv_bytes);
    let expected = aes_cmac(&beacon_key(net_key), &authenticated);
    Some(Beacon {
        flags: beacon[1],
        network_id,
        iv_index: u32::from_be_bytes([iv_bytes[0], iv_bytes[1], iv_bytes[2], iv_bytes[3]]),
        cmac_ok: expected[..8] == beacon[14..22],
        network_id_matches: k3(net_key) == network_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let mut out = Vec::with_capacity(clean.len() / 2);
        let bytes = clean.as_bytes();
        for pair in bytes.chunks(2) {
            let text = std::str::from_utf8(pair).expect("utf8");
            out.push(u8::from_str_radix(text, 16).expect("hex"));
        }
        out
    }

    fn key(text: &str) -> Key {
        let bytes = hex(text);
        let mut out = [0u8; 16];
        out.copy_from_slice(&bytes);
        out
    }

    fn hex_of(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    // 8.1.1 s1
    #[test]
    fn s1_matches_vector() {
        assert_eq!(hex_of(&s1(b"test")), "b73cefbd641ef2ea598c2b6efb62f79c");
    }

    // 8.1.3 k2 (flooding)
    #[test]
    fn k2_matches_flooding_vector() {
        let keys = k2(&key("f7a2a44f8e8a8029064f173ddc1e2b00"), b"\x00");
        assert_eq!(keys.nid, 0x7f);
        assert_eq!(hex_of(&keys.encryption), "9f589181a0f50de73c8070c7a6d27f46");
        assert_eq!(hex_of(&keys.privacy), "4c715bd4a64b938f99b453351653124f");
    }

    // 8.2.2 encryption and privacy keys
    #[test]
    fn k2_matches_network_vector() {
        let keys = k2(&key("7dd7364cd842ad18c17c2b820c84c3d6"), b"\x00");
        assert_eq!(keys.nid, 0x68);
        assert_eq!(hex_of(&keys.encryption), "0953fa93e7caac9638f58820220a398e");
        assert_eq!(hex_of(&keys.privacy), "8b84eedec100067d670971dd2aa700cf");
    }

    #[test]
    fn k3_matches_vector() {
        let id = k3(&key("7dd7364cd842ad18c17c2b820c84c3d6"));
        assert_eq!(hex_of(&id), "3ecaff672f673370");
    }

    #[test]
    fn k4_matches_vectors() {
        assert_eq!(k4(&key("3216d1509884b533248541792b877f98")), 0x38);
        assert_eq!(k4(&key("63964771734fbd76e3b40519d1d94a48")), 0x26);
    }

    #[test]
    fn nonces_match_vector() {
        assert_eq!(
            hex_of(&net_nonce(false, 0x03, 0x07080b, 0x1234, 0x12345677)),
            "000307080b1234000012345677"
        );
        assert_eq!(
            hex_of(&app_nonce(0x07080b, 0x1234, 0xb529, 0x12345677)),
            "010007080b1234b52912345677"
        );
    }

    // 8.3.22 full packet, application key with AID and AKF, virtual address AAD
    #[test]
    fn builds_vector_packet_byte_for_byte() {
        let net_key = key("7dd7364cd842ad18c17c2b820c84c3d6");
        let app_key = key("63964771734fbd76e3b40519d1d94a48");
        let aad = hex("0073e7e4d8b9440faf8415df4c56c0e1");
        let message = AccessMessage {
            net_key: &net_key,
            key: &app_key,
            seq: 0x07080b,
            src: 0x1234,
            dst: 0xb529,
            ttl: 0x03,
            iv_index: 0x12345677,
            app_key: true,
            aad: Some(&aad),
        };
        let packet = build_access(&message, &hex("d50a0048656c6c6f"));
        assert_eq!(
            hex_of(&packet),
            "e8d85caecef1e3ed31f3fdcf88a411135fea55df730b6b28e255"
        );
    }

    #[test]
    fn round_trip_decodes_own_packet() {
        let net_key = key("7dd7364cd842ad18c17c2b820c84c3d6");
        let app_key = key("63964771734fbd76e3b40519d1d94a48");
        let message = AccessMessage {
            net_key: &net_key,
            key: &app_key,
            seq: 4200,
            src: 0x00ff,
            dst: 0x0002,
            ttl: 5,
            iv_index: 0,
            app_key: true,
            aad: None,
        };
        let payload = [0x82, 0x07, 0xf4, 0x01, 0x07];
        let packet = build_access(&message, &payload);

        let pdu = parse_network(&net_key, &packet, 0).expect("decode");
        assert_eq!(pdu.src, 0x00ff);
        assert_eq!(pdu.dst, 0x0002);
        assert_eq!(pdu.seq, 4200);
        assert!(!pdu.ctl);

        let transport = parse_transport(&pdu.transport).expect("transport");
        assert!(!transport.segmented);
        assert!(transport.app_key);
        assert_eq!(transport.aid, k4(&app_key));

        let access = decrypt_access(
            &app_key,
            &transport.payload,
            pdu.seq,
            pdu.src,
            pdu.dst,
            0,
            false,
        )
        .expect("access");
        assert_eq!(access, payload);
    }

    #[test]
    fn wrong_network_key_is_rejected() {
        let net_key = key("7dd7364cd842ad18c17c2b820c84c3d6");
        let app_key = key("63964771734fbd76e3b40519d1d94a48");
        let message = AccessMessage {
            net_key: &net_key,
            key: &app_key,
            seq: 7,
            src: 0x00ff,
            dst: 0x0002,
            ttl: 5,
            iv_index: 0,
            app_key: true,
            aad: None,
        };
        let packet = build_access(&message, &[0x82, 0x01]);
        let stranger = key("000102030405060708090a0b0c0d0e0f");
        assert!(parse_network(&stranger, &packet, 0).is_err());
    }

    // 8.3.6 transport header layout for a segmented access message
    #[test]
    fn parses_segmented_transport_header() {
        let transport = parse_transport(&hex("8026ac01ee9dddfd2169326d23f3afdf")).expect("transport");
        assert!(transport.segmented);
        assert!(!transport.app_key);
        assert_eq!(transport.aid, 0);
        assert_eq!(transport.seq_zero, Some(0x09ab));
        assert_eq!(transport.seg_o, 0);
        assert_eq!(transport.seg_n, 1);
    }

    #[test]
    fn parses_segmented_transport_header_with_akf() {
        let transport = parse_transport(&hex("c026ac01ee9dddfd2169326d23f3afdf")).expect("transport");
        assert!(transport.app_key);
        assert_eq!(transport.aid, 0);
        assert_eq!(transport.seq_zero, Some(0x09ab));
    }

    // 8.4.3 secure network beacon
    #[test]
    fn beacon_verifies_with_correct_key() {
        let net_key = key("7dd7364cd842ad18c17c2b820c84c3d6");
        let beacon = parse_beacon(&hex("01003ecaff672f673370123456788ea261582f364f6f"), &net_key)
            .expect("beacon");
        assert!(beacon.cmac_ok);
        assert!(beacon.network_id_matches);
        assert_eq!(beacon.iv_index, 0x12345678);
    }

    #[test]
    fn config_appkey_add_matches_the_specified_layout() {
        let app_key = [0xab; 16];
        let payload = config_appkey_add(0x0000, 0x0001, &app_key);
        assert_eq!(payload.len(), 23);
        assert_eq!(&payload[..2], &[0x80, 0x00]);
        assert_eq!(&payload[2..4], &[0x00, 0x00]);
        assert_eq!(&payload[4..6], &[0x01, 0x00]);
        assert_eq!(&payload[6..22], &app_key);
        assert_eq!(payload[22], 0x00);
    }

    #[test]
    fn vendor_sleep_packet_marks_sleep_only_when_the_lamp_should_be_dark() {
        // `on == true` means "the lamp should be lit", so the sleep octet is 0.
        // Passing the inverse made every brightness change put the fixture to
        // sleep, which was observed live (bridge reported sleep=true after a
        // 42 % write).
        assert_eq!(vendor::sleep_packet(true)[2], 0x00);
        assert_eq!(vendor::sleep_packet(false)[2], 0x01);
    }

    #[test]
    fn vendor_access_payload_carries_three_octet_opcode_and_company_id() {
        let payload = vendor::access_payload(vendor::VENDOR_SELECTOR, &[0x00, 0x07, 0x00]);
        assert_eq!(payload.len(), 6);
        assert_eq!(payload[0], 0xC0 | (vendor::VENDOR_SELECTOR as u8 & 0x3F));
        assert_eq!(&payload[1..3], &[0x11, 0x02]);
        assert_eq!(&payload[3..], &[0x00, 0x07, 0x00]);
    }

    #[test]
    fn telink_on_off_writes_the_flag_and_a_valid_checksum() {
        assert_eq!(telink::on_off(true), [0x8D, 0, 0, 0, 0, 0, 0, 0, 0x01, 0x8C]);
        assert_eq!(telink::on_off(false), [0x8C, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x8C]);
    }

    #[test]
    fn telink_brightness_splits_the_intensity_across_two_fields() {
        // 1000 = 0b1111_1010: low two bits 0b10 ride in low64, the rest in high16.
        assert_eq!(
            telink::brightness(1000),
            [0x89, 0, 0, 0, 0, 0, 0, 0, 0xFA, 0x8F]
        );
        assert_eq!(telink::brightness(0), [0x8F, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x8F]);
    }

    #[test]
    fn telink_checksum_is_the_modulo_256_sum_of_the_other_nine_octets() {
        for intensity in [0u16, 1, 2, 3, 4, 500, 999, 1000] {
            let packet = telink::brightness(intensity);
            let sum = packet[1..]
                .iter()
                .fold(0u8, |acc, byte| acc.wrapping_add(*byte));
            assert_eq!(packet[0], sum, "intensity {intensity}");
        }
    }

    #[test]
    fn telink_access_payload_prefixes_the_opcode() {
        let payload = telink::access_payload(&telink::status_request());
        assert_eq!(payload.len(), 11);
        assert_eq!(payload[0], 0x26);
        assert_eq!(payload[9], 0x00);
        assert_eq!(payload[10], 0x0E);
    }

    // ---------- Telink 0x26 readback ----------
    //
    // Byte vectors from `E:/amaran-qa-evidence/2026-12-01-telink-readback`:
    // the three hardware-captured vectors of `theontho/amaran-cli` and the live
    // answer of this fixture, identical in five runs over three connections.

    #[test]
    fn telink_decodes_the_live_fixture_status() {
        let access = hex("260c0100000040a1280002");
        let packet = telink::status_packet(&access).expect("status packet");
        let state = telink::decode_state(packet).expect("decode");
        assert!(state.awake, "live reply: awake");
        assert_eq!(state.mode, telink::Mode::Cct);
        assert_eq!(state.intensity, 0, "live reply: 0 of 1000");
        assert_eq!(state.cct_kelvin, Some(6500));
        assert_eq!(state.gm, Some(0));
    }

    #[test]
    fn telink_decodes_the_reference_hardware_vectors() {
        // awake, 1 %, 3200 K, G/M neutral
        let awake = telink::decode_state(&hex("da010000004001940202")).expect("awake");
        assert!(awake.awake);
        assert_eq!(awake.intensity, 10);
        assert_eq!(awake.cct_kelvin, Some(3200));
        assert_eq!(awake.gm, Some(0));

        // The `da`/`d9` pair differs in exactly one octet: the awake flag. The
        // intensity is unchanged, so the two fields must never be derived from
        // each other.
        let sleeping = telink::decode_state(&hex("d9000000004001940202")).expect("sleeping");
        assert!(!sleeping.awake);
        assert_eq!(sleeping.intensity, 10);

        // sleeping, 6500 K
        let dark = telink::decode_state(&hex("8d0000000040a1a80202")).expect("dark");
        assert!(!dark.awake);
        assert_eq!(dark.cct_kelvin, Some(6500));
    }

    #[test]
    fn telink_zero_intensity_is_not_sleep() {
        // The live reply says awake=1 while intensity is 0: an awake lamp with
        // its LEDs dark. Zero percent must never be read as a sleep flag, and
        // the awake bit must never be read as brightness.
        let state = telink::decode_state(&hex("0c0100000040a1280002")).expect("decode");
        assert!(state.awake);
        assert_eq!(state.intensity, 0);
    }

    #[test]
    fn telink_status_rejects_a_malformed_checksum() {
        // Same bytes as the live reply with one payload octet flipped: a bad
        // checksum has to be an error, never a fabricated 0.
        let broken = hex("260c0100000040a1280003");
        let packet = telink::status_packet(&broken).expect("framed");
        assert_eq!(
            telink::decode_state(packet),
            Err(telink::DecodeError::Checksum {
                found: 0x0C,
                expected: 0x0D,
            })
        );
    }

    #[test]
    fn telink_status_rejects_wrong_lengths_and_modes() {
        assert_eq!(
            telink::decode_state(&hex("0c0100000040a12800")),
            Err(telink::DecodeError::Length(9))
        );
        assert_eq!(
            telink::decode_state(&hex("0c0100000040a128000200")),
            Err(telink::DecodeError::Length(11))
        );
        // Mode octet 0x03 is neither CCT (2) nor HSI (1) in any decoder.
        assert_eq!(
            telink::decode_state(&hex("0d0100000040a1280003")),
            Err(telink::DecodeError::UnknownMode(0x03))
        );
    }

    #[test]
    fn telink_status_packet_needs_the_telink_opcode_and_eleven_octets() {
        let live = hex("260c0100000040a1280002");
        assert_eq!(
            telink::status_packet(&live),
            Some(&live[1..]),
            "0x26 + 10 octets"
        );
        // Every reference decoder accepts 0x27 as well; the fixture has never
        // answered on it, so it is accepted as a reply marker only.
        let mut alternate = live.clone();
        alternate[0] = telink::ACCESS_OPCODE_ALT;
        assert_eq!(telink::status_packet(&alternate), Some(&alternate[1..]));
        // A SIG status (0x82 0x08 …) is not a Telink readback.
        assert_eq!(telink::status_packet(&hex("82080080")), None);
        // Neither is a Telink packet without the opcode.
        assert_eq!(telink::status_packet(&live[1..]), None);
        // Nor a truncated one.
        assert_eq!(telink::status_packet(&live[..10]), None);
    }

    #[test]
    fn telink_readback_matches_only_the_requested_level() {
        // These models quantize to whole percent, so a request off the grid may
        // come back one bucket off; anything further is a mismatch.
        assert!(telink::readback_matches(425, 425));
        assert!(telink::readback_matches(420, 425));
        assert!(telink::readback_matches(430, 425));
        assert!(!telink::readback_matches(415, 425));
        assert!(!telink::readback_matches(900, 425));
        // Zero is exact: it is the one value that also means "awake, LEDs dark".
        assert!(telink::readback_matches(0, 0));
        assert!(!telink::readback_matches(10, 0));
        assert!(!telink::readback_matches(990, 1000));
    }

    #[test]
    fn access_sequence_freshness_handles_repeats_and_wrap() {
        // A repeated packet carries the same counter and must never confirm a
        // write; the counter is 24 bit on the wire and wraps.
        assert!(!seq_is_newer(0x0708, 0x0708), "a repeat is not newer");
        assert!(seq_is_newer(0x0709, 0x0708));
        assert!(!seq_is_newer(0x0708, 0x0709));
        assert!(seq_is_newer(0x0000, 0x00FF_FFFF), "wrap forward");
        assert!(!seq_is_newer(0x00FF_FFFF, 0x0000), "wrap backward");
        assert!(seq_is_newer(0x0001, 0x00FF_FFFE));
    }

    #[test]
    fn telink_status_rejects_the_extended_cct_range() {
        // Bit 42 is the next-generation CCT-range flag, and the two reference
        // decoders disagree on it: `amaran-cli` throws, `amaran-BLE-control`
        // reads the CCT field as kelvin/10 + 1000. Verge declares no CCT
        // extension, so the frame is refused instead of guessed.
        let mut packet = hex("da010000004001940202");
        packet[5] |= 0x04; // bit 42 = data[5] bit 2 (data[0] is the checksum)
        packet[0] = packet[1..]
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        assert_eq!(
            telink::decode_state(&packet),
            Err(telink::DecodeError::ExtendedCct)
        );
        // The same frame without the flag still decodes.
        let mut plain = packet.clone();
        plain[5] &= !0x04;
        plain[0] = plain[1..]
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        assert_eq!(telink::decode_state(&plain).map(|state| state.cct_kelvin), Ok(Some(3200)));
    }

    #[test]
    fn unicast_addresses_are_the_only_single_node_targets() {
        assert!(is_unicast_address(0x0001));
        assert!(is_unicast_address(0x0002));
        assert!(is_unicast_address(0x7FFF));
        assert!(!is_unicast_address(0x0000), "unassigned");
        assert!(!is_unicast_address(0x8000), "virtual");
        assert!(!is_unicast_address(0xBFFF), "virtual");
        assert!(!is_unicast_address(0xC000), "group");
        assert!(!is_unicast_address(0xFEFF), "group");
        assert!(!is_unicast_address(0xFF00), "fixed label");
        assert!(!is_unicast_address(0xFFFC), "all-nodes");
        assert!(!is_unicast_address(0xFFFE), "all-proxies");
        assert!(!is_unicast_address(0xFFFF), "all-friends");
    }

    #[test]
    fn config_model_app_bind_targets_element_model_and_key() {
        let payload = config_model_app_bind(0x0002, 0x0001, 0x0000);
        assert_eq!(payload.len(), 8);
        assert_eq!(&payload[..2], &[0x80, 0x3D]);
        assert_eq!(&payload[2..4], &[0x02, 0x00]);
        assert_eq!(&payload[4..6], &[0x01, 0x00]);
        assert_eq!(&payload[6..8], &[0x00, 0x00]);
    }

    #[test]
    fn config_payloads_are_encrypted_by_the_device_key_path() {
        // Config messages travel under the device key: AKF=0, AID=0.
        let net_key = key("7dd7364cd842ad18c17c2b820c84c3d6");
        let device_key = key("9d6dd0e96eb25dc19a40ed9914f8f03f");
        let message = AccessMessage {
            net_key: &net_key,
            key: &device_key,
            seq: 11,
            src: 0x00ff,
            dst: 0x0002,
            ttl: 5,
            iv_index: 0,
            app_key: false,
            aad: None,
        };
        let payload = config_model_app_bind(0x0002, 1, 0);
        let packet = build_access(&message, &payload);

        let pdu = parse_network(&net_key, &packet, 0).expect("decode");
        let transport = parse_transport(&pdu.transport).expect("transport");
        assert!(!transport.app_key, "device key messages clear AKF");
        assert_eq!(transport.aid, 0);
        let access =
            decrypt_access(&device_key, &transport.payload, pdu.seq, pdu.src, pdu.dst, 0, true)
                .expect("access");
        assert_eq!(access, payload);
    }

    #[test]
    fn beacon_rejects_wrong_key() {        let stranger = key("000102030405060708090a0b0c0d0e0f");
        let beacon = parse_beacon(&hex("01003ecaff672f673370123456788ea261582f364f6f"), &stranger)
            .expect("beacon");
        assert!(!beacon.cmac_ok);
        assert!(!beacon.network_id_matches);
    }
}
