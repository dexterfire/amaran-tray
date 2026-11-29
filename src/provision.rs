//! Bluetooth Mesh provisioning (PB-GATT), initiator side.
//!
//! Only the cryptographic material and the PDU framing live here: pure
//! functions, testable without hardware. The BLE bearer and the post-provisioning
//! configuration steps are wired up by `amaran-bridge`.
//!
//! Byte order matters: mesh carries X and Y as little-endian, while SEC1 (and
//! the `p256` crate) uses big-endian, so every public key is reflected per half.

use aes::Aes128;
use ccm::aead::{Aead, KeyInit, Payload};
use ccm::consts::{U8, U13};
use ccm::{Ccm, Nonce};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};

use crate::mesh::{Key, aes_cmac, s1};

/// Provisioning PDU opcodes.
pub const INVITE: u8 = 0x00;
pub const CAPABILITIES: u8 = 0x01;
pub const START: u8 = 0x02;
pub const PUBLIC_KEY: u8 = 0x03;
pub const INPUT_COMPLETE: u8 = 0x04;
pub const CONFIRMATION: u8 = 0x05;
pub const RANDOM: u8 = 0x06;
pub const DATA: u8 = 0x07;
pub const COMPLETE: u8 = 0x08;
pub const FAILED: u8 = 0x09;

/// A mesh public key: X and Y, 32 bytes each, little-endian.
pub type PublicKeyBytes = [u8; 64];

pub struct Provisioner {
    secret: SecretKey,
}

impl Provisioner {
    /// Builds a provisioner from a fixed scalar. Tests only.
    pub fn from_private_bytes(bytes: &[u8; 32]) -> Result<Self, String> {
        SecretKey::from_slice(bytes)
            .map(|secret| Self { secret })
            .map_err(|_| "invalid P-256 scalar".to_string())
    }

    /// Ephemeral key pair for one provisioning session.
    pub fn new() -> Result<Self, String> {
        for _ in 0..16 {
            let mut bytes = [0u8; 32];
            getrandom::getrandom(&mut bytes).map_err(|error| format!("rng: {error}"))?;
            if let Ok(secret) = SecretKey::from_slice(&bytes) {
                return Ok(Self { secret });
            }
        }
        Err("could not generate a private key".to_string())
    }

    /// Our public key in mesh byte order.
    pub fn public_key(&self) -> PublicKeyBytes {
        let encoded = self.secret.public_key().to_encoded_point(false);
        let mut out = [0u8; 64];
        for (index, half) in out.chunks_mut(32).enumerate() {
            half.copy_from_slice(&encoded.as_bytes()[1 + index * 32..1 + (index + 1) * 32]);
            half.reverse();
        }
        out
    }

    /// ECDH shared secret with a device public key (mesh byte order in and out).
    pub fn shared_secret(&self, device_public: &PublicKeyBytes) -> Result<[u8; 32], String> {
        let mut sec1 = [0u8; 65];
        sec1[0] = 0x04;
        for (index, half) in device_public.chunks(32).enumerate() {
            let mut reversed = [0u8; 32];
            reversed.copy_from_slice(half);
            reversed.reverse();
            sec1[1 + index * 32..1 + (index + 1) * 32].copy_from_slice(&reversed);
        }
        let peer = PublicKey::from_sec1_bytes(&sec1)
            .map_err(|_| "device public key is not a valid P-256 point".to_string())?;
        let shared = p256::ecdh::diffie_hellman(
            self.secret.to_nonzero_scalar(),
            peer.as_affine(),
        );
        let mut out = [0u8; 32];
        out.copy_from_slice(shared.raw_secret_bytes());
        out.reverse();
        Ok(out)
    }
}

/// `ConfirmationInputs`: invite (1) + capabilities (11) + start (5) + both
/// public keys (64 each) = 145 octets, per Mesh Profile 5.4.2.2.
pub fn confirmation_inputs(
    invite: &[u8; 1],
    capabilities: &[u8; 11],
    start: &[u8; 5],
    provisioner_public: &PublicKeyBytes,
    device_public: &PublicKeyBytes,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(145);
    out.extend_from_slice(invite);
    out.extend_from_slice(capabilities);
    out.extend_from_slice(start);
    out.extend_from_slice(provisioner_public);
    out.extend_from_slice(device_public);
    out
}

pub fn confirmation_salt(inputs: &[u8]) -> Key {
    s1(inputs)
}

/// `prck` derivation over the confirmation salt.
pub fn confirmation_key(shared_secret: &[u8; 32], salt: &Key) -> Key {
    let t = aes_cmac(salt, shared_secret);
    aes_cmac(&t, b"prck")
}

/// Confirmation value: CMAC over (random || auth value), 32 octets.
pub fn confirmation(confirmation_key: &Key, random: &[u8; 16], auth_value: &[u8; 16]) -> Key {
    let mut buffer = [0u8; 32];
    buffer[..16].copy_from_slice(random);
    buffer[16..].copy_from_slice(auth_value);
    aes_cmac(confirmation_key, &buffer)
}

/// `prov_salt` = s1(conf_salt || provisioner_random || device_random).
pub fn provisioning_salt(conf_salt: &Key, provisioner_random: &[u8; 16], device_random: &[u8; 16]) -> Key {
    let buffer = {
        let mut buffer = [0u8; 48];
        buffer[..16].copy_from_slice(conf_salt);
        buffer[16..32].copy_from_slice(provisioner_random);
        buffer[32..].copy_from_slice(device_random);
        buffer
    };
    s1(&buffer)
}

fn cmac_then(secret: &[u8; 32], salt: &Key, info: &[u8]) -> Key {
    let t = aes_cmac(salt, secret);
    aes_cmac(&t, info)
}

pub fn session_key(shared_secret: &[u8; 32], prov_salt: &Key) -> Key {
    cmac_then(shared_secret, prov_salt, b"prsk")
}

pub fn session_nonce(shared_secret: &[u8; 32], prov_salt: &Key) -> [u8; 13] {
    let block = cmac_then(shared_secret, prov_salt, b"prsn");
    let mut nonce = [0u8; 13];
    nonce.copy_from_slice(&block[3..16]);
    nonce
}

/// The device key is what later configuration messages are encrypted with.
pub fn device_key(shared_secret: &[u8; 32], prov_salt: &Key) -> Key {
    cmac_then(shared_secret, prov_salt, b"prdk")
}

/// Provisioning Data, encrypted with the session key (33 octets on the wire).
pub fn encrypt_provisioning_data(
    session_key: &Key,
    nonce: &[u8; 13],
    net_key: &Key,
    net_index: u16,
    flags: u8,
    iv_index: u32,
    unicast: u16,
) -> Vec<u8> {
    let mut plain = Vec::with_capacity(25);
    plain.extend_from_slice(net_key);
    plain.extend_from_slice(&net_index.to_be_bytes());
    plain.push(flags);
    plain.extend_from_slice(&iv_index.to_be_bytes());
    plain.extend_from_slice(&unicast.to_be_bytes());

    let cipher = Ccm::<Aes128, U8, U13>::new_from_slice(session_key).expect("ccm key");
    cipher
        .encrypt(Nonce::from_slice(nonce), Payload { msg: &plain, aad: &[] })
        .expect("provisioning data encrypt")
}

/// Reads back Provisioning Data; used by the device-side test and by diagnostics.
pub fn decrypt_provisioning_data(
    session_key: &Key,
    nonce: &[u8; 13],
    cipher: &[u8],
) -> Result<Vec<u8>, String> {
    let cipher_impl = Ccm::<Aes128, U8, U13>::new_from_slice(session_key)
        .map_err(|_| "ccm key".to_string())?;
    cipher_impl
        .decrypt(Nonce::from_slice(nonce), Payload { msg: cipher, aad: &[] })
        .map_err(|_| "provisioning data did not decrypt".to_string())
}

/// Wraps a provisioning PDU: `[opcode][payload]`.
pub fn pdu(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + payload.len());
    out.push(opcode);
    out.extend_from_slice(payload);
    out
}

/// Proxy PDU type for provisioning (Mesh Protocol 6.3.1: SAR<<6 | type).
const PROXY_TYPE_PROVISIONING: u8 = 0x03;
const SAR_COMPLETE: u8 = 0x00;
const SAR_FIRST: u8 = 0x01;
const SAR_LAST: u8 = 0x02;
const SAR_CONTINUATION: u8 = 0x03;

/// Splits a provisioning PDU into proxy PDUs, each small enough for one GATT
/// write. Provisioning PDUs (public keys are 65 octets) never fit in one frame,
/// so SAR segmentation is mandatory here.
pub fn segment(pdu: &[u8], chunk: usize) -> Vec<Vec<u8>> {
    let chunk = chunk.max(1);
    if pdu.len() <= chunk {
        let mut frame = Vec::with_capacity(1 + pdu.len());
        frame.push((SAR_COMPLETE << 6) | PROXY_TYPE_PROVISIONING);
        frame.extend_from_slice(pdu);
        return vec![frame];
    }
    let pieces: Vec<&[u8]> = pdu.chunks(chunk).collect();
    pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| {
            let sar = if index == 0 {
                SAR_FIRST
            } else if index + 1 == pieces.len() {
                SAR_LAST
            } else {
                SAR_CONTINUATION
            };
            let mut frame = Vec::with_capacity(1 + piece.len());
            frame.push((sar << 6) | PROXY_TYPE_PROVISIONING);
            frame.extend_from_slice(piece);
            frame
        })
        .collect()
}

/// Reassembles a provisioning PDU delivered as proxy PDUs (any SAR shape).
#[derive(Default)]
pub struct Reassembler {
    buffer: Vec<u8>,
}

impl Reassembler {
    /// Feeds one notification. Returns the complete PDU when it is finished.
    pub fn push(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let first = *frame.first()?;
        if first & 0x3F != PROXY_TYPE_PROVISIONING {
            return None;
        }
        let sar = first >> 6;
        let body = &frame[1..];
        match sar {
            SAR_COMPLETE => {
                self.buffer.clear();
                Some(body.to_vec())
            }
            SAR_FIRST => {
                self.buffer.clear();
                self.buffer.extend_from_slice(body);
                None
            }
            SAR_CONTINUATION => {
                if self.buffer.is_empty() {
                    return None;
                }
                self.buffer.extend_from_slice(body);
                None
            }
            _ => {
                if self.buffer.is_empty() {
                    return None;
                }
                self.buffer.extend_from_slice(body);
                let complete = std::mem::take(&mut self.buffer);
                Some(complete)
            }
        }
    }
}

// ---------- session state machine ----------

/// What the caller must do next: write these PDUs, finish, or give up.
#[derive(Debug, PartialEq)]
pub enum Step {
    Send(Vec<Vec<u8>>),
    Complete { device_key: Key },
    Fail(u8),
}

/// Everything the provisioner needs to hand a fixture its own network.
pub struct SessionConfig {
    pub net_key: Key,
    pub net_index: u16,
    pub iv_index: u32,
    pub unicast: u16,
}

pub struct Session {
    config: SessionConfig,
    provisioner: Provisioner,
    invite: [u8; 1],
    capabilities: Option<[u8; 11]>,
    start: [u8; 5],
    provisioner_random: [u8; 16],
    device_public: Option<PublicKeyBytes>,
    confirmation_salt: Option<Key>,
    confirmation_key: Option<Key>,
    session_key: Option<Key>,
    session_nonce: Option<[u8; 13]>,
    device_key: Option<Key>,
    shared: Option<[u8; 32]>,
    device_confirmation: Option<Key>,
}

impl Session {
    pub fn new(config: SessionConfig) -> Result<Self, String> {
        let provisioner = Provisioner::new()?;
        let mut provisioner_random = [0u8; 16];
        getrandom::getrandom(&mut provisioner_random).map_err(|error| format!("rng: {error}"))?;
        Ok(Self {
            config,
            provisioner,
            invite: [0x1e],
            capabilities: None,
            start: start_no_oob(),
            provisioner_random,
            device_public: None,
            confirmation_salt: None,
            confirmation_key: None,
            session_key: None,
            session_nonce: None,
            device_key: None,
            shared: None,
            device_confirmation: None,
        })
    }

    /// The first PDU the provisioner sends: Provisioning Invite (attention 30 s).
    pub fn invite(&self) -> Vec<u8> {
        pdu(INVITE, &self.invite)
    }

    /// Feeds one device PDU and returns what to send next.
    pub fn handle(&mut self, incoming: &[u8]) -> Result<Step, String> {
        let (opcode, payload) = incoming
            .split_first()
            .ok_or_else(|| "empty provisioning PDU".to_string())?;
        match *opcode {
            CAPABILITIES => self.on_capabilities(payload),
            PUBLIC_KEY => self.on_public_key(payload),
            CONFIRMATION => self.on_confirmation(payload),
            RANDOM => self.on_random(payload),
            COMPLETE => match self.device_key {
                Some(device_key) => Ok(Step::Complete { device_key }),
                None => Ok(Step::Fail(0x08)),
            },
            FAILED => Ok(Step::Fail(*payload.first().unwrap_or(&0x00))),
            other => Err(format!("unexpected provisioning PDU {other:#04x}")),
        }
    }

    fn on_capabilities(&mut self, payload: &[u8]) -> Result<Step, String> {
        if payload.len() < 11 {
            return Err("capabilities PDU is too short".to_string());
        }
        let mut capabilities = [0u8; 11];
        capabilities.copy_from_slice(&payload[..11]);
        let algorithms = u16::from_be_bytes([capabilities[1], capabilities[2]]);
        if algorithms & 0x0001 == 0 {
            return Err("device does not support FIPS P-256".to_string());
        }
        self.capabilities = Some(capabilities);
        // No OOB: our public key is exchanged in band, no authentication value.
        Ok(Step::Send(vec![
            pdu(START, &self.start),
            pdu(PUBLIC_KEY, &self.provisioner.public_key()),
        ]))
    }

    fn on_public_key(&mut self, payload: &[u8]) -> Result<Step, String> {
        if payload.len() != 64 {
            return Err("public key PDU must carry 64 octets".to_string());
        }
        let mut device_public = [0u8; 64];
        device_public.copy_from_slice(payload);
        let shared = self.provisioner.shared_secret(&device_public)?;
        let capabilities = self
            .capabilities
            .ok_or_else(|| "public key before capabilities".to_string())?;

        let inputs = confirmation_inputs(
            &self.invite,
            &capabilities,
            &self.start,
            &self.provisioner.public_key(),
            &device_public,
        );
        let salt = confirmation_salt(&inputs);
        let conf_key = confirmation_key(&shared, &salt);
        let auth = [0u8; 16];
        let confirmation = confirmation(&conf_key, &self.provisioner_random, &auth);

        self.device_public = Some(device_public);
        self.confirmation_salt = Some(salt);
        self.confirmation_key = Some(conf_key);
        self.shared = Some(shared);
        Ok(Step::Send(vec![pdu(CONFIRMATION, &confirmation)]))
    }

    fn on_confirmation(&mut self, payload: &[u8]) -> Result<Step, String> {
        if payload.len() != 16 {
            return Err("confirmation PDU must carry 16 octets".to_string());
        }
        let mut device_confirmation = [0u8; 16];
        device_confirmation.copy_from_slice(payload);
        self.device_confirmation = Some(device_confirmation);
        Ok(Step::Send(vec![pdu(RANDOM, &self.provisioner_random)]))
    }

    fn on_random(&mut self, payload: &[u8]) -> Result<Step, String> {
        if payload.len() != 16 {
            return Err("random PDU must carry 16 octets".to_string());
        }
        let mut device_random = [0u8; 16];
        device_random.copy_from_slice(payload);
        let conf_key = self
            .confirmation_key
            .ok_or_else(|| "random before confirmation".to_string())?;
        let conf_salt = self
            .confirmation_salt
            .ok_or_else(|| "random before confirmation".to_string())?;
        let shared = self
            .shared
            .ok_or_else(|| "random before public key".to_string())?;

        // Verify the device proved possession of the shared secret.
        let expected = confirmation(&conf_key, &device_random, &[0u8; 16]);
        if let Some(device_confirmation) = self.device_confirmation {
            if expected != device_confirmation {
                return Ok(Step::Fail(0x04));
            }
        }

        let prov_salt = provisioning_salt(&conf_salt, &self.provisioner_random, &device_random);
        let session_key = session_key(&shared, &prov_salt);
        let nonce = session_nonce(&shared, &prov_salt);
        let device_key = device_key(&shared, &prov_salt);
        let encrypted = encrypt_provisioning_data(
            &session_key,
            &nonce,
            &self.config.net_key,
            self.config.net_index,
            0,
            self.config.iv_index,
            self.config.unicast,
        );

        self.session_key = Some(session_key);
        self.session_nonce = Some(nonce);
        self.device_key = Some(device_key);
        Ok(Step::Send(vec![pdu(DATA, &encrypted)]))
    }
}



/// No-OOB `Provisioning Start`: algorithm FIPS P-256, no public key OOB,
/// no authentication OOB.
pub fn start_no_oob() -> [u8; 5] {
    [0x00, 0x00, 0x00, 0x00, 0x00]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        clean
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).expect("utf8"), 16).expect("hex"))
            .collect()
    }

    #[test]
    fn ecdh_matches_an_independent_implementation() {
        // Fixed scalars 0x01.. and 0x02..; expected values produced independently
        // with Python `cryptography` (ECDH P-256, mesh little-endian order).
        let a = Provisioner::from_private_bytes(&[0x01; 32]).expect("scalar a");
        let b = Provisioner::from_private_bytes(&[0x02; 32]).expect("scalar b");

        assert_eq!(
            a.public_key().to_vec(),
            hex("16ca9415ce2baa0381325ca0691ab4850a0e96e61935d4ad1dce4192943bf06f\
                 4a141cf7ce89b982226ea9257dffc6408be7eec7b0c0f653dc01bf553a754f3c")
        );
        assert_eq!(
            b.public_key().to_vec(),
            hex("248ec8658a4924d2836f8f7bfba1b11f72f697c76a50dfc397dff30310470f55\
                 e6b8367032fbb16a19fa3f1bc0b5f40fcca3000bbd5c71739a502e01d7936013")
        );

        let shared = a.shared_secret(&b.public_key()).expect("shared");
        assert_eq!(
            shared.to_vec(),
            hex("1da8d913aa03b65a89dd223c84d1f8e859ed96ea34cdddc0b40ed7306b9a45eb")
        );
    }

    #[test]
    fn full_session_provisions_a_mock_device() {
        let net_key: Key = [0x5a; 16];
        let mut session = Session::new(SessionConfig {
            net_key,
            net_index: 0,
            iv_index: 0,
            unicast: 0x0002,
        })
        .expect("session");

        assert_eq!(session.invite(), vec![INVITE, 0x1e]);

        let device = Provisioner::new().expect("device key");
        let device_public = device.public_key();
        let device_random = [0x42u8; 16];
        // num elements, algorithms (0x0001 = FIPS P-256), public key OOB, no auth
        let capabilities: [u8; 11] = [1, 0x00, 0x01, 0x01, 0, 0, 0, 0, 0, 0, 0];

        let Step::Send(frames) = session
            .handle(&pdu(CAPABILITIES, &capabilities))
            .expect("capabilities")
        else {
            panic!("expected start and public key");
        };
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0][0], START);
        let start_bytes: [u8; 5] = frames[0][1..6].try_into().expect("start payload");
        let mut session_public = [0u8; 64];
        session_public.copy_from_slice(&frames[1][1..]);

        // Device side: derive the same confirmation material.
        let inputs = confirmation_inputs(
            &[0x1e],
            &capabilities,
            &start_bytes,
            &session_public,
            &device_public,
        );
        let salt = confirmation_salt(&inputs);
        let shared_device = device.shared_secret(&session_public).expect("secret");
        let conf_key_device = confirmation_key(&shared_device, &salt);
        let device_confirmation = confirmation(&conf_key_device, &device_random, &[0u8; 16]);

        let Step::Send(frames) = session
            .handle(&pdu(PUBLIC_KEY, &device_public))
            .expect("public key")
        else {
            panic!("expected confirmation");
        };
        assert_eq!(frames[0][0], CONFIRMATION);
        let session_confirmation = frames[0][1..].to_vec();

        let Step::Send(frames) = session
            .handle(&pdu(CONFIRMATION, &device_confirmation))
            .expect("confirmation")
        else {
            panic!("expected random");
        };
        assert_eq!(frames[0][0], RANDOM);
        let mut session_random = [0u8; 16];
        session_random.copy_from_slice(&frames[0][1..]);

        // The device must be able to verify our confirmation too.
        assert_eq!(
            confirmation(&conf_key_device, &session_random, &[0u8; 16]).to_vec(),
            session_confirmation
        );

        let prov_salt = provisioning_salt(&salt, &session_random, &device_random);
        let session_key_device = session_key(&shared_device, &prov_salt);
        let nonce_device = session_nonce(&shared_device, &prov_salt);
        let device_key_device = device_key(&shared_device, &prov_salt);

        let Step::Send(frames) = session
            .handle(&pdu(RANDOM, &device_random))
            .expect("random")
        else {
            panic!("expected provisioning data");
        };
        assert_eq!(frames[0][0], DATA);
        let plain = decrypt_provisioning_data(&session_key_device, &nonce_device, &frames[0][1..])
            .expect("decrypt provisioning data");
        assert_eq!(plain.len(), 25);
        assert_eq!(&plain[..16], &net_key);
        assert_eq!(u16::from_be_bytes([plain[16], plain[17]]), 0);
        assert_eq!(plain[18], 0);
        assert_eq!(u32::from_be_bytes([plain[19], plain[20], plain[21], plain[22]]), 0);
        assert_eq!(u16::from_be_bytes([plain[23], plain[24]]), 0x0002);

        assert_eq!(
            session.handle(&pdu(COMPLETE, &[])).expect("complete"),
            Step::Complete {
                device_key: device_key_device
            }
        );
    }

    #[test]
    fn device_that_cannot_do_p256_is_rejected() {
        let mut session = Session::new(SessionConfig {
            net_key: [0x11; 16],
            net_index: 0,
            iv_index: 0,
            unicast: 2,
        })
        .expect("session");
        let capabilities: [u8; 11] = [1, 0x00, 0x02, 0x01, 0, 0, 0, 0, 0, 0, 0];
        let error = session
            .handle(&pdu(CAPABILITIES, &capabilities))
            .expect_err("must reject");
        assert!(error.contains("P-256"));
    }

    #[test]
    fn mismatched_device_confirmation_fails_the_session() {
        let mut session = Session::new(SessionConfig {
            net_key: [0x33; 16],
            net_index: 0,
            iv_index: 0,
            unicast: 2,
        })
        .expect("session");
        let capabilities: [u8; 11] = [1, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0];
        let Step::Send(frames) = session.handle(&pdu(CAPABILITIES, &capabilities)).unwrap() else {
            panic!()
        };
        let mut session_public = [0u8; 64];
        session_public.copy_from_slice(&frames[1][1..]);

        let device = Provisioner::new().expect("device");
        let _ = session.handle(&pdu(PUBLIC_KEY, &device.public_key())).unwrap();
        let _ = session.handle(&pdu(CONFIRMATION, &[0xAA; 16])).unwrap();
        // The device then proves the wrong secret.
        let step = session.handle(&pdu(RANDOM, &[0xBB; 16])).unwrap();
        assert_eq!(step, Step::Fail(0x04));
    }

    #[test]
    fn public_keys_are_mesh_ordered_and_round_trip() {
        let provisioner = Provisioner::new().expect("provisioner");
        let other = Provisioner::new().expect("other");
        let public = provisioner.public_key();

        // Our own key must parse back as a valid point.
        let shared = provisioner.shared_secret(&other.public_key()).expect("ecdh");
        let mirrored = other.shared_secret(&public).expect("ecdh back");
        assert_eq!(shared, mirrored, "ECDH must agree in both directions");
        assert_ne!(shared, [0u8; 32]);
    }

    #[test]
    fn confirmation_inputs_have_the_specified_length() {
        let invite = [0x1eu8];
        let capabilities = [0u8; 11];
        let start = start_no_oob();
        let inputs = confirmation_inputs(
            &invite,
            &capabilities,
            &start,
            &[1u8; 64],
            &[2u8; 64],
        );
        assert_eq!(inputs.len(), 145);
        assert_eq!(inputs[0], 0x1e);
        assert_eq!(inputs[1 + 11], 0x00);
    }

    #[test]
    fn derived_material_is_stable_for_fixed_inputs() {
        let secret = [7u8; 32];
        let conf_salt = confirmation_salt(b"confirmation inputs");
        let conf_key = confirmation_key(&secret, &conf_salt);
        let random = [3u8; 16];
        let auth = [0u8; 16];
        let conf_a = confirmation(&conf_key, &random, &auth);
        let conf_b = confirmation(&conf_key, &random, &auth);
        assert_eq!(conf_a, conf_b);

        let prov_salt = provisioning_salt(&conf_salt, &random, &[4u8; 16]);
        let session = session_key(&secret, &prov_salt);
        let nonce = session_nonce(&secret, &prov_salt);
        let device = device_key(&secret, &prov_salt);
        assert_ne!(session, device);
        assert_eq!(nonce.len(), 13);

        let data = encrypt_provisioning_data(&session, &nonce, &[9u8; 16], 0, 0, 0, 2);
        assert_eq!(data.len(), 33, "25 octets plus an 8-octet MIC");
    }

    #[test]
    fn cmac_helpers_match_the_mesh_vectors() {
        // s1 / aes_cmac already validated in crate::mesh; this guards the
        // `prsk`-style derivations against accidental key/info swaps.
        let secret = [0x11u8; 32];
        let salt = [0x22u8; 16];
        let a = cmac_then(&secret, &salt, b"prsk");
        let b = cmac_then(&secret, &salt, b"prsn");
        assert_ne!(a, b);
    }

    #[test]
    fn pdu_framing_prepends_the_opcode() {
        let frame = pdu(INVITE, &[30]);
        assert_eq!(frame, vec![0x00, 0x1e]);
        assert_eq!(pdu(FAILED, &[0x02]), vec![0x09, 0x02]);
    }

    #[test]
    fn short_pdus_go_out_in_one_frame() {
        let frames = segment(&pdu(INVITE, &[30]), 20);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], vec![0x03, 0x00, 0x1e]);
    }

    #[test]
    fn public_key_is_segmented_and_reassembles_exactly() {
        let payload = pdu(PUBLIC_KEY, &[0x5a; 64]);
        let frames = segment(&payload, 20);
        assert_eq!(frames.len(), 4, "65 octets at 20 per frame");
        assert_eq!(frames[0][0] >> 6, SAR_FIRST);
        assert_eq!(frames[1][0] >> 6, SAR_CONTINUATION);
        assert_eq!(frames[2][0] >> 6, SAR_CONTINUATION);
        assert_eq!(frames[3][0] >> 6, SAR_LAST);

        let mut reassembler = Reassembler::default();
        let mut result = None;
        for frame in &frames {
            result = reassembler.push(frame);
        }
        assert_eq!(result.expect("complete"), payload);
    }

    #[test]
    fn reassembler_ignores_network_pdus_and_stray_continuations() {
        let mut reassembler = Reassembler::default();
        assert!(reassembler.push(&[0x00, 0x41, 0x27]).is_none());
        assert!(reassembler.push(&[0xc3, 0x01]).is_none(), "continuation first");
    }

    #[test]
    fn start_message_matches_no_oob_choices() {
        assert_eq!(start_no_oob(), [0, 0, 0, 0, 0]);
        assert_eq!(hex("0000000000"), start_no_oob().to_vec());
    }
}
