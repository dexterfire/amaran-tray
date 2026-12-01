//! `amaran-bridge`: serves the Amaran Desktop WebSocket protocol v1 on
//! `127.0.0.1:12345` by controlling the lamp directly over Bluetooth LE mesh.
//!
//! Why it exists: Amaran Desktop accepts `set_intensity` and reports success
//! without changing the fixture (measured, `docs/adr/0004-direct-ble.md`).
//! The tray stays a thin WebSocket client and does not notice who serves the port.
//!
//! BLE uses WinRT directly (the same calls bleak makes, including
//! `GattSession.MaintainConnection`, without which service discovery stalls on
//! this fixture). Mesh Proxy is exclusive: Amaran Desktop must not hold the lamp.

use std::env;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use amaran_tray::mesh::{self, AccessMessage, Key};
use rusqlite::Connection;
use serde::Deserialize;

use windows::core::Result as WinResult;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
    GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataWriter;

const PROXY_SERVICE: &str = "00001828-0000-1000-8000-00805f9b34fb";
const PROXY_DATA_IN: &str = "00002add-0000-1000-8000-00805f9b34fb";
const PROXY_DATA_OUT: &str = "00002ade-0000-1000-8000-00805f9b34fb";

const OP_ONOFF_SET: u8 = 0x02;
const OP_ONOFF_GET: [u8; 2] = [0x82, 0x01];
const OP_LEVEL_GET: [u8; 2] = [0x82, 0x05];
const OP_LEVEL_SET: u8 = 0x07;
const OP_ONOFF_STATUS: u16 = 0x8204;
const OP_LEVEL_STATUS: u16 = 0x8208;

const TTL: u8 = 5;
/// Default unicast source: distinct from Desktop's (0x0001) replay window.
const SRC_DEFAULT: u16 = 0x00FF;

/// GATT write timeout of the legacy paths. Kept as it was: only the
/// brightness-only mode passes its own remaining budget.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Source address brightness-only mode requires, never substitutes.
///
/// The fixture's Mesh Proxy forwards statuses only to sources on the whitelist
/// Amaran Desktop installs (measured: `0x0001` and `0xFFFF`), and the lamp's
/// replies arrive addressed to `0x0001` (2026-12-01 evidence, §1). With the
/// default `0x00FF` every write is applied and no status ever comes back, so
/// the mode can never confirm what it wrote. Other sources with one more
/// whitelist entry are plausible but have not been measured, so the operator
/// has to name `0x0001` explicitly instead of the bridge quietly adopting it.
const BRIGHTNESS_SOURCE: u16 = 0x0001;

/// Parses `AMARAN_BRIDGE_SRC`: decimal, or hex with a `0x` prefix.
fn parse_source_address(value: &str) -> Option<u16> {
    let trimmed = value.trim();
    match trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        Some(hex) => u16::from_str_radix(hex, 16).ok(),
        None => trimmed.parse().ok(),
    }
}

/// Source address used in every frame we send.
///
/// The fixture's Mesh Proxy keeps a proxy filter list. Amaran Desktop installs
/// a whitelist of `0x0001` and `0xFFFF`, and that list can outlive its session:
/// our frames then reach the lamp, but its replies are never forwarded to a
/// source the list does not name. `AMARAN_BRIDGE_SRC` lets an operator align
/// with the whitelist (e.g. `1`) without a rebuild, see ADR 0006.
fn source_address() -> u16 {
    let Ok(value) = std::env::var("AMARAN_BRIDGE_SRC") else {
        return SRC_DEFAULT;
    };
    match parse_source_address(&value) {
        Some(address) => address,
        None => {
            eprintln!("[cfg] AMARAN_BRIDGE_SRC={value:?} is not a number, using {SRC_DEFAULT:#06x}");
            SRC_DEFAULT
        }
    }
}

/// Why brightness-only mode cannot run with this `AMARAN_BRIDGE_SRC` value.
///
/// Decided from the environment before any BLE operation, and never by
/// substituting the required address.
fn brightness_source_error(value: Option<&str>) -> Option<String> {
    let requirement = format!(
        "AMARAN_BRIDGE_TELINK_BRIGHTNESS requires AMARAN_BRIDGE_SRC={BRIGHTNESS_SOURCE} \
         (0x{BRIGHTNESS_SOURCE:04X}): the proxy whitelist Amaran Desktop installs forwards the \
         lamp's statuses to that address, and without them a brightness write can never be \
         confirmed"
    );
    match value {
        None => Some(format!(
            "{requirement}; AMARAN_BRIDGE_SRC is not set (the default is {SRC_DEFAULT:#06x})"
        )),
        Some(text) => match parse_source_address(text) {
            Some(BRIGHTNESS_SOURCE) => None,
            Some(other) => Some(format!(
                "{requirement}; AMARAN_BRIDGE_SRC={text:?} is {other:#06X}"
            )),
            None => Some(format!(
                "{requirement}; AMARAN_BRIDGE_SRC={text:?} is not a number"
            )),
        },
    }
}

/// Why `address` cannot be the destination of an access message.
///
/// A group, virtual or all-nodes destination reaches several lamps at once and
/// cannot be confirmed by the readback of the one lamp this bridge follows, so
/// the frame is refused before it reaches the GATT layer.
fn destination_error(address: u16) -> Option<String> {
    if mesh::is_unicast_address(address) {
        return None;
    }
    Some(format!(
        "node address {address:#06X} is not a unicast address (0x0001..=0x7FFF): a group, \
         virtual or fixed group destination cannot be confirmed by one lamp's readback"
    ))
}

const IV_INDEX: u32 = 0;

// ---------- configuration ----------

#[derive(Clone, Debug)]
struct Device {
    name: String,
    node_id: String,
    mac: String,
    address: u16,
}

#[derive(Clone, Debug)]
struct Credentials {
    net_key: Key,
    app_key: Key,
    /// Kept for config-model operations; not used yet.
    #[allow(dead_code)]
    device_key: Key,
    device: Device,
}

#[derive(Deserialize)]
struct BridgeFile {
    net_key: String,
    app_key: String,
    device_key: String,
    mac: String,
    node_address: u16,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    node_id: Option<String>,
}

fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_hex_key(text: &str, what: &str) -> Result<Key, String> {
    let clean: String = text.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() != 32 {
        return Err(format!(
            "{what}: expected 32 hex characters, got {}",
            clean.len()
        ));
    }
    let mut out = [0u8; 16];
    for (index, chunk) in clean.as_bytes().chunks(2).enumerate() {
        let pair = std::str::from_utf8(chunk).map_err(|_| format!("{what}: bad utf8"))?;
        out[index] = u8::from_str_radix(pair, 16).map_err(|_| format!("{what}: bad hex"))?;
    }
    Ok(out)
}

fn credentials() -> Result<Credentials, String> {
    let override_path = exe_dir().join("bridge.json");
    if override_path.exists() {
        let text = std::fs::read_to_string(&override_path)
            .map_err(|error| format!("bridge.json: {error}"))?;
        let file: BridgeFile =
            serde_json::from_str(&text).map_err(|error| format!("bridge.json: {error}"))?;
        return Ok(Credentials {
            net_key: parse_hex_key(&file.net_key, "net_key")?,
            app_key: parse_hex_key(&file.app_key, "app_key")?,
            device_key: parse_hex_key(&file.device_key, "device_key")?,
            device: Device {
                name: file.name.unwrap_or_else(|| "Amaran".to_string()),
                node_id: file
                    .node_id
                    .unwrap_or_else(|| format!("{:04X}", file.node_address)),
                mac: file.mac,
                address: file.node_address,
            },
        });
    }
    credentials_from_desktop()
}

/// Reads the credentials Amaran Desktop already provisioned, so the bridge needs
/// no separate pairing step. The database is opened read-only and never written.
fn credentials_from_desktop() -> Result<Credentials, String> {
    let appdata = env::var("APPDATA").map_err(|_| "APPDATA is not set".to_string())?;
    let db = PathBuf::from(appdata)
        .join("amaran Desktop")
        .join("80619421_secure_id")
        .join("amaran.db");
    if !db.exists() {
        return Err(format!(
            "no bridge.json and no Amaran Desktop database at {}",
            db.display()
        ));
    }
    let connection = Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("open {}: {error}", db.display()))?;

    let (net_hex, app_hex): (String, String) = connection
        .query_row("SELECT net_key, app_key FROM mesh LIMIT 1", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(|error| format!("mesh table: {error}"))?;

    let (name, mac, address, device_hex): (String, String, i64, String) = connection
        .query_row(
            "SELECT name, mac_address, node_address, device_key FROM fixtures LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|error| format!("fixtures table: {error}"))?;

    Ok(Credentials {
        net_key: parse_hex_key(&net_hex, "net_key")?,
        app_key: parse_hex_key(&app_hex, "app_key")?,
        device_key: parse_hex_key(&device_hex, "device_key")?,
        device: Device {
            node_id: format!("{address:04X}"),
            name,
            mac,
            address: address as u16,
        },
    })
}

// ---------- one-time credential import ----------

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Copies the already-provisioned credentials out of the vendor database into
/// `bridge.json` next to the exe, so the bridge no longer needs Amaran Desktop
/// to be installed at all.
fn import_keys() -> Result<PathBuf, String> {
    let creds = credentials_from_desktop()?;
    let path = exe_dir().join("bridge.json");
    let payload = serde_json::json!({
        "net_key": hex_encode(&creds.net_key),
        "app_key": hex_encode(&creds.app_key),
        "device_key": hex_encode(&creds.device_key),
        "mac": creds.device.mac,
        "node_address": creds.device.address,
        "name": creds.device.name,
        "node_id": creds.device.node_id,
    });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|error| format!("bridge.json: {error}"))?;
    std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(path)
}

// ---------- sequence numbers ----------
fn sequence_path() -> PathBuf {
    exe_dir().join("amaran-bridge.seq")
}

/// Loads the next sequence number. A fresh install starts at a safe base; an
/// unreadable or corrupt file is a hard error, because silently restarting the
/// counter would make every frame be dropped by the fixture's replay protection.
fn load_sequence() -> Result<u32, String> {
    let path = sequence_path();
    if !path.exists() {
        let start = 4000u32;
        save_sequence(start)?;
        return Ok(start);
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    text.trim()
        .parse()
        .map_err(|_| format!("{}: not a sequence number", path.display()))
}

/// Writes the counter atomically: a crash can lose the temp file, never the value.
fn save_sequence(value: u32) -> Result<(), String> {
    let path = sequence_path();
    let temp = path.with_extension("seq.tmp");
    std::fs::write(&temp, value.to_string())
        .map_err(|error| format!("{}: {error}", temp.display()))?;
    std::fs::rename(&temp, &path).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(())
}

// ---------- BLE link ----------

#[derive(Default)]
struct LampState {
    level: Option<u16>,
    on: Option<bool>,
    updated: Option<Instant>,
    on_updated: Option<Instant>,
    /// Latest Telink `0x26` status, a plane of its own: never folded into
    /// `level`/`on`, because the SIG statuses above contradict it on this
    /// fixture (2026-12-01 readback evidence, §6).
    telink: Option<TelinkReadback>,
    /// Why the last Telink status was rejected, so a readback timeout can say
    /// whether the lamp answered with something that did not decode.
    telink_error: Option<String>,
}

/// One decoded Telink status, kept with the sequence number that carried it.
#[derive(Clone, Copy, Debug)]
struct TelinkReadback {
    state: mesh::telink::State,
    /// Access sequence of the frame. A retransmission repeats it, so "newer"
    /// is what separates a fresh answer from a repeated one.
    seq: u32,
    /// Local arrival time: the same freshness rule `wait_for_level` uses.
    at: Instant,
}

/// Whether `candidate` supersedes `previous` in the snapshot.
///
/// The lamp retransmits frames, and a retransmission keeps its access sequence,
/// so an equal sequence is a repeat of what is already stored and must not
/// overwrite it.
fn readback_is_newer(previous: Option<&TelinkReadback>, candidate: &TelinkReadback) -> bool {
    previous.map_or(true, |previous| {
        mesh::seq_is_newer(candidate.seq, previous.seq)
    })
}

fn note_status(state: &Arc<Mutex<LampState>>, payload: &[u8], seq: u32, modes: Modes) {
    // A Telink status is `0x26` (or `0x27`) plus the 10-byte packed packet. It
    // is a different plane from the SIG statuses below and the only readback of
    // the level the brightness-only mode writes.
    if let Some(packet) = mesh::telink::status_packet(payload) {
        if modes.telink {
            eprintln!(
                "[ble] telink status {}",
                payload
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            );
        }
        if !(modes.telink || modes.telink_brightness) {
            return;
        }
        match mesh::telink::decode_state(packet) {
            Ok(decoded) => {
                let candidate = TelinkReadback {
                    state: decoded,
                    seq,
                    at: Instant::now(),
                };
                if let Ok(mut guard) = state.lock() {
                    if readback_is_newer(guard.telink.as_ref(), &candidate) {
                        guard.telink = Some(candidate);
                    }
                    guard.telink_error = None;
                }
                eprintln!(
                    "[ble] telink readback awake={} mode={:?} intensity={} cct={:?} gm={:?}",
                    decoded.awake,
                    decoded.mode,
                    decoded.intensity,
                    decoded.cct_kelvin,
                    decoded.gm
                );
            }
            Err(error) => {
                eprintln!("[ble] telink status ignored: {error}");
                if let Ok(mut guard) = state.lock() {
                    guard.telink_error = Some(error.to_string());
                }
            }
        }
        return;
    }
    if payload.len() < 2 || payload[0] & 0x80 == 0 {
        return;
    }
    // Light Lightness Status (`0x4E`) is a one-octet opcode followed by the
    // present value, so it cannot share the two-octet path below.
    if payload[0] == 0x4E && payload.len() >= 3 {
        let level = u16::from_le_bytes([payload[1], payload[2]]);
        if let Ok(mut guard) = state.lock() {
            guard.level = Some(level.min(1000));
            guard.updated = Some(Instant::now());
        }
        return;
    }
    let opcode = (u16::from(payload[0]) << 8) | u16::from(payload[1]);
    let params = &payload[2..];
    let Ok(mut guard) = state.lock() else {
        return;
    };
    match opcode {
        OP_LEVEL_STATUS if params.len() >= 2 => {
            let level = i16::from_le_bytes([params[0], params[1]]);
            if level >= 0 {
                guard.level = Some(level as u16);
            } else if guard.on == Some(false) {
                // 0x8000 means "unknown"; with the fixture off that is 0.
                guard.level = Some(0);
            }
            guard.updated = Some(Instant::now());
        }
        OP_ONOFF_STATUS if !params.is_empty() => {
            let on = params[0] & 0x01 == 1;
            guard.on = Some(on);
            if !on {
                guard.level = Some(0);
            }
            let now = Instant::now();
            guard.updated = Some(now);
            guard.on_updated = Some(now);
        }
        _ => {}
    }
}

fn uuid_matches(value: windows::core::GUID, expected: &str) -> bool {
    format!("{:?}", value).eq_ignore_ascii_case(expected)
}

/// Blocks on a WinRT async operation with a deadline, so a stuck device can
/// never wedge the worker thread.
fn wait_op<T: windows::core::RuntimeType>(
    operation: &windows_future::IAsyncOperation<T>,
    timeout: Duration,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match operation.Status().map_err(|error| error.to_string())? {
            windows_future::AsyncStatus::Completed => {
                return operation.GetResults().map_err(|error| error.to_string())
            }
            windows_future::AsyncStatus::Canceled => {
                return Err("operation canceled".to_string())
            }
            windows_future::AsyncStatus::Error => return Err("operation failed".to_string()),
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err("operation timed out".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// How far one GATT write got, as far as the stack can honestly tell.
///
/// The distinction is the whole point: a call the stack refused says nothing
/// left the process, while a started write whose result never arrived may well
/// have reached the lamp. Reporting the second one as "not applied" is a lie
/// about a lamp that may already have changed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WriteOutcome {
    /// The stack reported `Success`.
    Sent,
    /// Refused before the stack took the frame: nothing left the process.
    NotSent(String),
    /// The stack took the frame but never reported `Success` (deadline, cancel,
    /// invalidated connection, protocol status). It may or may not have reached
    /// the lamp.
    InDoubt(String),
}

impl WriteOutcome {
    /// The legacy contract, unchanged: `Ok` only for a confirmed `Success`, with
    /// the messages the 5 s paths have always produced.
    fn into_result(self) -> Result<(), String> {
        match self {
            Self::Sent => Ok(()),
            Self::NotSent(reason) | Self::InDoubt(reason) => Err(reason),
        }
    }
}

/// What became of one started write. Deliberately not a `Result`: a missing
/// result never means the frame stayed here.
enum WriteCompletion {
    /// The stack reported this status.
    Reported(GattCommunicationStatus),
    /// No result within the deadline; `Cancel` was called (best effort).
    TimedOut,
    /// The operation reported itself canceled.
    Canceled,
    /// The operation or its status query failed.
    Failed(String),
}

fn write_outcome(completion: WriteCompletion) -> WriteOutcome {
    match completion {
        WriteCompletion::Reported(GattCommunicationStatus::Success) => WriteOutcome::Sent,
        WriteCompletion::Reported(status) => {
            WriteOutcome::InDoubt(format!("write rejected: {status:?}"))
        }
        WriteCompletion::TimedOut => {
            WriteOutcome::InDoubt("write async: operation timed out".to_string())
        }
        WriteCompletion::Canceled => {
            WriteOutcome::InDoubt("write async: operation canceled".to_string())
        }
        WriteCompletion::Failed(error) => WriteOutcome::InDoubt(format!("write async: {error}")),
    }
}

/// Waits for a started GATT write and, on the deadline, cancels it.
///
/// `Cancel` only keeps an abandoned operation from outliving the command: the
/// stack may already have handed the frame to the controller, so a canceled
/// write is unknown, never "not sent".
fn wait_write(
    operation: &windows_future::IAsyncOperation<GattCommunicationStatus>,
    timeout: Duration,
) -> WriteCompletion {
    let deadline = Instant::now() + timeout;
    loop {
        match operation.Status() {
            Ok(windows_future::AsyncStatus::Completed) => {
                return match operation.GetResults() {
                    Ok(status) => WriteCompletion::Reported(status),
                    Err(error) => WriteCompletion::Failed(error.to_string()),
                }
            }
            Ok(windows_future::AsyncStatus::Canceled) => return WriteCompletion::Canceled,
            Ok(windows_future::AsyncStatus::Error) => {
                return WriteCompletion::Failed("operation failed".to_string())
            }
            Ok(_) => {}
            Err(error) => return WriteCompletion::Failed(error.to_string()),
        }
        if Instant::now() >= deadline {
            let _ = operation.Cancel();
            return WriteCompletion::TimedOut;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct Lamp {
    device: BluetoothLEDevice,
    _session: GattSession,
    data_in: GattCharacteristic,
    _data_out: GattCharacteristic,
    _handler: TypedEventHandler<GattCharacteristic, GattValueChangedEventArgs>,
}

fn mac_to_address(mac: &str) -> u64 {
    let clean: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    u64::from_str_radix(&clean, 16).unwrap_or(0)
}

fn find_proxy_service(services: &[GattDeviceService]) -> Option<GattDeviceService> {
    services
        .iter()
        .find(|service| service.Uuid().is_ok_and(|uuid| uuid_matches(uuid, PROXY_SERVICE)))
        .cloned()
}

fn collect_services(device: &BluetoothLEDevice) -> Result<Vec<GattDeviceService>, String> {
    let operation = device
        .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|error| format!("services call: {error}"))?;
    let result = wait_op(&operation, Duration::from_secs(15)).map_err(|error| format!("services: {error}"))?;
    if result.Status().map_err(|error| error.to_string())? != GattCommunicationStatus::Success {
        return Err("service enumeration returned a failure status".to_string());
    }
    Ok(result
        .Services()
        .map_err(|error| format!("services list: {error}"))?
        .into_iter()
        .collect())
}

fn collect_characteristics(service: &GattDeviceService) -> Result<Vec<GattCharacteristic>, String> {
    let operation = service
        .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .map_err(|error| format!("characteristics call: {error}"))?;
    let result =
        wait_op(&operation, Duration::from_secs(15)).map_err(|error| format!("characteristics: {error}"))?;
    if result.Status().map_err(|error| error.to_string())? != GattCommunicationStatus::Success {
        return Err("characteristic enumeration returned a failure status".to_string());
    }
    Ok(result
        .Characteristics()
        .map_err(|error| format!("characteristics list: {error}"))?
        .into_iter()
        .collect())
}

fn pick(characteristics: &[GattCharacteristic], uuid: &str) -> Option<GattCharacteristic> {
    characteristics
        .iter()
        .find(|characteristic| {
            characteristic
                .Uuid()
                .is_ok_and(|value| uuid_matches(value, uuid))
        })
        .cloned()
}

impl Lamp {
    fn connect(
        creds: &Credentials,
        state: Arc<Mutex<LampState>>,
        modes: Modes,
        verbose: bool,
    ) -> Result<Self, String> {
        let address = mac_to_address(&creds.device.mac);
        let operation = BluetoothLEDevice::FromBluetoothAddressAsync(address)
            .map_err(|error| format!("BluetoothLEDevice: {error}"))?;
        let device = wait_op(&operation, Duration::from_secs(10)).map_err(|error| format!("open device: {error}"))?;
        if device.Name().is_ok_and(|name| !name.is_empty()) && verbose {
            eprintln!("[ble] device: {:?}", device.Name().unwrap_or_default());
        }

        // Without a maintained GATT session this fixture never finishes service
        // discovery (bleak works precisely because it does this).
        let device_id = device
            .BluetoothDeviceId()
            .map_err(|error| format!("device id: {error}"))?;
        let session_operation = GattSession::FromDeviceIdAsync(&device_id)
            .map_err(|error| format!("GattSession: {error}"))?;
        let session =
            wait_op(&session_operation, Duration::from_secs(10)).map_err(|error| format!("gatt session: {error}"))?;
        let _ = session.SetMaintainConnection(true);

        let services = collect_services(&device)?;
        if verbose {
            eprintln!("[ble] services: {}", services.len());
        }
        let proxy = find_proxy_service(&services).ok_or_else(|| {
            "lamp does not expose the Mesh Proxy service: Amaran Desktop is probably holding it"
                .to_string()
        })?;

        let characteristics = collect_characteristics(&proxy)?;
        let data_in = pick(&characteristics, PROXY_DATA_IN)
            .ok_or_else(|| "Mesh Proxy Data In missing".to_string())?;
        let data_out = pick(&characteristics, PROXY_DATA_OUT)
            .ok_or_else(|| "Mesh Proxy Data Out missing".to_string())?;

        let handler_state = state.clone();
        let creds_for_handler = creds.clone();
        let verbose_handler = verbose;
        let handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
            move |_sender, args| {
                if verbose_handler {
                    eprintln!("[ble] value-changed callback");
                }
                // `Ref` derefs to `Option<T>`; a null argument is possible in theory.
                if let Some(event) = &*args {
                    if let Ok(buffer) = event.CharacteristicValue() {
                        if let Ok(bytes) = read_buffer(&buffer) {
                            handle_notification(
                                &creds_for_handler,
                                &handler_state,
                                modes,
                                &bytes,
                                verbose_handler,
                            );
                        }
                    }
                }
                Ok(())
            },
        );
        data_out
            .ValueChanged(&handler)
            .map_err(|error| format!("subscribe: {error}"))?;

        let notify_operation = data_out
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )
            .map_err(|error| format!("notify config: {error}"))?;
        let notify_status = wait_op(&notify_operation, Duration::from_secs(10)).map_err(|error| format!("notify enable: {error}"))?;
        if notify_status != GattCommunicationStatus::Success {
            return Err("could not enable Mesh Proxy notifications".to_string());
        }

        let lamp = Self {
            device,
            _session: session,
            data_in,
            _data_out: data_out.clone(),
            _handler: handler,
        };
        // No proxy filter is installed: a conformant Proxy Configuration message
        // has to be a CTL network PDU (Mesh Protocol 6.5). Reads still arrive in
        // this setup, most likely via the proxy's auto-whitelist of a client
        // source (6.6); that mechanism is measured behaviour here, not a spec
        // guarantee. See ADR 0005.
        if verbose {
            eprintln!("[ble] proxy ready");
        }
        Ok(lamp)
    }

    fn write_proxy(&mut self, frame: &[u8]) -> Result<(), String> {
        self.write_proxy_within(frame, WRITE_TIMEOUT).into_result()
    }

    /// Same write, but the caller owns the deadline and gets back how far the
    /// frame actually got.
    ///
    /// Everything up to `WriteValueWithOptionAsync` returning is `NotSent`, the
    /// call having refused the frame. From there on the stack owns it, so no
    /// outcome below is reported as "not sent". The `NotSent` reasons are the
    /// messages the legacy paths have always produced, unchanged.
    fn write_proxy_within(&mut self, frame: &[u8], timeout: Duration) -> WriteOutcome {
        let writer = match DataWriter::new() {
            Ok(writer) => writer,
            Err(error) => return WriteOutcome::NotSent(error.to_string()),
        };
        if let Err(error) = writer.WriteBytes(frame) {
            return WriteOutcome::NotSent(error.to_string());
        }
        let buffer = match writer.DetachBuffer() {
            Ok(buffer) => buffer,
            Err(error) => return WriteOutcome::NotSent(error.to_string()),
        };
        let operation = match self
            .data_in
            .WriteValueWithOptionAsync(&buffer, GattWriteOption::WriteWithoutResponse)
        {
            Ok(operation) => operation,
            Err(error) => return WriteOutcome::NotSent(format!("write: {error}")),
        };
        write_outcome(wait_write(&operation, timeout))
    }

    /// Installs the proxy filter that Amaran Desktop installs before it logs in.
    ///
    /// Whitelist with our own source address: the fixture then forwards its
    /// replies back to us. Without this step commands are applied but every
    /// status is dropped by the proxy, so reads look dead.
    fn apply_proxy_filter(
        &mut self,
        creds: &Credentials,
        sequence: &mut u32,
        verbose: bool,
    ) -> Result<(), String> {
        let message = |seq: u32| AccessMessage {
            net_key: &creds.net_key,
            key: &creds.app_key,
            seq,
            src: source_address(),
            dst: 0x0000,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: true,
            aad: None,
        };

        let source = source_address();
        let steps: [(&str, Vec<u8>); 2] = [
            (
                "set_type",
                mesh::proxy_filter::set_type(mesh::proxy_filter::TYPE_WHITELIST),
            ),
            ("add_addresses", mesh::proxy_filter::add_addresses(&[source])),
        ];

        for (name, payload) in steps {
            let seq = *sequence;
            save_sequence(seq.wrapping_add(1) & 0x00FF_FFFF)?;
            *sequence = seq.wrapping_add(1) & 0x00FF_FFFF;

            let packet = mesh::build_proxy_config(&message(seq), &payload);
            let mut frame = Vec::with_capacity(packet.len() + 1);
            frame.push(0x00);
            frame.extend_from_slice(&packet);
            self.write_proxy(&frame).map_err(|error| format!("{name}: {error}"))?;
            if verbose {
                eprintln!("[ble] proxy filter {name}: {payload:02x?}");
            }
            thread::sleep(Duration::from_millis(80));
        }
        Ok(())
    }

    fn write_access(&mut self, creds: &Credentials, payload: &[u8], sequence: &mut u32) -> Result<(), String> {
        self.write_access_within(creds, payload, sequence, WRITE_TIMEOUT)
            .into_result()
    }

    /// Sends an access message, refusing any destination that is not one lamp's
    /// unicast address before a sequence number is spent or a GATT write is
    /// queued, and reporting how far the frame got.
    fn write_access_within(
        &mut self,
        creds: &Credentials,
        payload: &[u8],
        sequence: &mut u32,
        timeout: Duration,
    ) -> WriteOutcome {
        if let Some(error) = destination_error(creds.device.address) {
            return WriteOutcome::NotSent(error);
        }
        // Reserve the number before sending: a lost packet is harmless, a reused
        // number is silently dropped by the fixture's replay protection.
        let seq = *sequence;
        if let Err(error) = save_sequence(seq.wrapping_add(1) & 0x00FF_FFFF) {
            return WriteOutcome::NotSent(error);
        }
        *sequence = seq.wrapping_add(1) & 0x00FF_FFFF;

        let message = AccessMessage {
            net_key: &creds.net_key,
            key: &creds.app_key,
            seq,
            src: source_address(),
            dst: creds.device.address,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: true,
            aad: None,
        };
        let packet = mesh::build_access(&message, payload);
        let mut frame = Vec::with_capacity(packet.len() + 1);
        frame.push(0x00);
        frame.extend_from_slice(&packet);
        self.write_proxy_within(&frame, timeout)
    }

    /// Sends a Config-model message under the device key.
    ///
    /// Binding the vendor model must happen before its messages can reach the
    /// operator: an unbound model accepts the frame and ignores it.
    fn write_config(
        &mut self,
        creds: &Credentials,
        payload: &[u8],
        sequence: &mut u32,
    ) -> Result<(), String> {
        if let Some(error) = destination_error(creds.device.address) {
            return Err(error);
        }
        let seq = *sequence;
        save_sequence(seq.wrapping_add(1) & 0x00FF_FFFF)?;
        *sequence = seq.wrapping_add(1) & 0x00FF_FFFF;

        let message = AccessMessage {
            net_key: &creds.net_key,
            key: &creds.device_key,
            seq,
            src: source_address(),
            dst: creds.device.address,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: false,
            aad: None,
        };
        let packet = mesh::build_access(&message, payload);
        let mut frame = Vec::with_capacity(packet.len() + 1);
        frame.push(0x00);
        frame.extend_from_slice(&packet);
        self.write_proxy(&frame)
    }

    fn is_connected(&self) -> bool {
        self.device
            .ConnectionStatus()
            .is_ok_and(|status| status == BluetoothConnectionStatus::Connected)
    }
}

fn read_buffer(buffer: &windows::Storage::Streams::IBuffer) -> WinResult<Vec<u8>> {
    let length = buffer.Length()? as usize;
    let reader = windows::Storage::Streams::DataReader::FromBuffer(buffer)?;
    let mut bytes = vec![0u8; length];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

fn handle_notification(
    creds: &Credentials,
    state: &Arc<Mutex<LampState>>,
    modes: Modes,
    data: &[u8],
    verbose: bool,
) {
    if verbose {
        let head: String = data
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        eprintln!("[ble] notify {} bytes: {head}", data.len());
    }
    if data.is_empty() || data[0] & 0x3F != 0x00 || data[0] >> 6 != 0 {
        return;
    }
    let Ok(pdu) = mesh::parse_network(&creds.net_key, &data[1..], IV_INDEX) else {
        return;
    };
    if pdu.ctl {
        return;
    }
    // The brightness-only mode drives exactly one lamp: a status from any other
    // source is not this lamp's readback and must never confirm a write.
    if modes.telink_brightness && pdu.src != creds.device.address {
        return;
    }
    let Some(transport) = mesh::parse_transport(&pdu.transport) else {
        return;
    };
    if transport.segmented {
        return;
    }
    let access = match mesh::decrypt_access(
        &creds.app_key,
        &transport.payload,
        pdu.seq,
        pdu.src,
        pdu.dst,
        IV_INDEX,
        false,
    ) {
        Some(access) => access,
        None => {
            // Config-model statuses (Vendor Model App Bind Status 0x8045 and
            // friends) travel under the device key. Without this fallback every
            // answer to a Config request was dropped before it could be read,
            // so the bind result was never observable.
            let Some(config) = mesh::decrypt_access(
                &creds.device_key,
                &transport.payload,
                pdu.seq,
                pdu.src,
                pdu.dst,
                IV_INDEX,
                true,
            ) else {
                return;
            };
            if verbose {
                eprintln!(
                    "[ble] config status {:04X} seq {}: {}",
                    pdu.src,
                    pdu.seq,
                    config.iter().map(|b| format!("{b:02x}")).collect::<String>()
                );
            }
            return;
        }
    };
    if verbose {
        eprintln!(
            "[ble] status {:04X} seq {}: {}",
            pdu.src,
            pdu.seq,
            access.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
    }
    note_status(state, &access, pdu.seq, modes);
}

// ---------- worker ----------

struct Command {
    kind: CommandKind,
    deadline: Instant,
}

enum CommandKind {
    SetLevel {
        level: u16,
        reply: Sender<Result<u16, String>>,
    },
    GetLevel {
        reply: Sender<Result<u16, String>>,
    },
    SetOnOff {
        on: bool,
        reply: Sender<Result<bool, String>>,
    },
    GetOnOff {
        reply: Sender<Result<bool, String>>,
    },
}

impl Command {
    fn is_expired(&self) -> bool {
        Instant::now() > self.deadline
    }

    fn reject(&self, reason: &str) {
        match &self.kind {
            CommandKind::SetLevel { reply, .. } | CommandKind::GetLevel { reply } => {
                let _ = reply.send(Err(reason.to_string()));
            }
            CommandKind::SetOnOff { reply, .. } | CommandKind::GetOnOff { reply } => {
                let _ = reply.send(Err(reason.to_string()));
            }
        }
    }
}

fn wait_for_level(state: &Arc<Mutex<LampState>>, since: Instant) -> Option<u16> {
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(25));
        let Ok(guard) = state.lock() else {
            return None;
        };
        if guard.updated.is_some_and(|updated| updated >= since) {
            return guard.level;
        }
    }
    // No fresh report: returning the cached value here would repeat exactly the
    // vendor behaviour this bridge exists to bypass.
    None
}

/// Waits for an `OnOff Status` newer than `since`; returns the raw `present` bit.
fn wait_for_onoff(state: &Arc<Mutex<LampState>>, since: Instant) -> Option<bool> {
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(25));
        let Ok(guard) = state.lock() else {
            return None;
        };
        if let Some(updated) = guard.on_updated {
            if updated >= since {
                return guard.on;
            }
        }
    }
    None
}

/// Waits until the lamp reports the `expected` on/off state.
///
/// A status that only echoes our own target is not proof: the fixture answers a
/// set with `present` equal to its *current* state, so accepting any fresh
/// report made `set_sleep` return success while the output stayed off. Only a
/// `present` that matches the request counts.
fn wait_for_onoff_matching(
    state: &Arc<Mutex<LampState>>,
    since: Instant,
    expected: bool,
) -> Option<bool> {
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(25));
        let Ok(guard) = state.lock() else {
            return None;
        };
        if let (Some(updated), Some(on)) = (guard.on_updated, guard.on) {
            if updated >= since && on == expected {
                return Some(on);
            }
        }
    }
    None
}

// ---------- Telink readback (brightness-only mode) ----------

/// One status request waits at most this long for its answer. Two attempts, the
/// two writes and the reply itself stay below the 2.5 s reply deadline the tray
/// allows (`Bridge::REPLY_TIMEOUT`).
const TELINK_STATUS_WAIT: Duration = Duration::from_millis(1000);
const TELINK_STATUS_ATTEMPTS: usize = 2;

/// Room kept free at the end of every command budget for serializing and
/// queueing the WebSocket reply, so the tray still sees it before its own
/// timeout expires.
const REPLY_RESERVE: Duration = Duration::from_millis(150);

/// Shortest status wait still worth starting: below this a retry would spend
/// budget without a real chance of an answer.
const MIN_STATUS_ATTEMPT: Duration = Duration::from_millis(250);

/// Poll interval of the status waits.
const STATUS_POLL: Duration = Duration::from_millis(25);

/// Time left for BLE work on a command whose reply is due at `deadline`.
///
/// `None` means the budget is spent: nothing else may be sent, because whatever
/// the lamp did could no longer reach the tray before it stopped waiting.
fn operation_budget_at(now: Instant, deadline: Instant) -> Option<Duration> {
    deadline
        .saturating_duration_since(now)
        .checked_sub(REPLY_RESERVE)
        .filter(|remaining| !remaining.is_zero())
}

fn operation_budget(deadline: Instant) -> Option<Duration> {
    operation_budget_at(Instant::now(), deadline)
}

/// How long one status attempt may wait: the attempt budget, capped by what is
/// left of the command.
fn status_wait(remaining: Duration) -> Duration {
    TELINK_STATUS_WAIT.min(remaining)
}

/// Whether a second attempt still fits. A retry that could only wait less than
/// `MIN_STATUS_ATTEMPT` is skipped instead of eating the first answer's place.
fn retry_allowed(remaining: Duration) -> bool {
    remaining >= MIN_STATUS_ATTEMPT
}

fn latest_telink(state: &Arc<Mutex<LampState>>) -> Option<TelinkReadback> {
    state.lock().ok().and_then(|guard| guard.telink)
}

/// The "no answer" message, carrying the reason the last status did not decode
/// when the lamp did answer with something malformed.
fn telink_timeout_error(state: &Arc<Mutex<LampState>>) -> String {
    let rejected = state
        .lock()
        .ok()
        .and_then(|guard| guard.telink_error.clone());
    match rejected {
        Some(error) => format!("no Telink status from the lamp (last status rejected: {error})"),
        None => "no Telink status from the lamp".to_string(),
    }
}

/// Fresh = arrived after `since` **and** stamped with a sequence newer than
/// `seen`.
///
/// Both halves are needed: the proxy may retransmit a packet (same sequence)
/// and an old status may be delivered again after a reconnect (same value, old
/// sequence), and neither is an answer to the write that just happened.
fn telink_is_fresh(readback: &TelinkReadback, since: Instant, seen: Option<u32>) -> bool {
    readback.at >= since && seen.map_or(true, |seq| mesh::seq_is_newer(readback.seq, seq))
}

/// Waits for the first fresh Telink status, without any expectation about its
/// level, and never past `until`.
fn wait_for_fresh_telink(
    state: &Arc<Mutex<LampState>>,
    since: Instant,
    seen: Option<u32>,
    until: Instant,
) -> Option<TelinkReadback> {
    loop {
        if let Some(readback) = latest_telink(state) {
            if telink_is_fresh(&readback, since, seen) {
                return Some(readback);
            }
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        thread::sleep(STATUS_POLL.min(remaining));
    }
}

/// Waits for a fresh Telink status whose level matches `level`, and never past
/// `until`.
///
/// A fresh status with another level is not accepted and not treated as a
/// timeout either: the wait continues in case a later status carries the new
/// level, and the last mismatch is what gets reported.
fn wait_for_telink_brightness(
    state: &Arc<Mutex<LampState>>,
    since: Instant,
    baseline: Option<u32>,
    level: u16,
    until: Instant,
) -> Result<TelinkReadback, String> {
    let mut seen = baseline;
    let mut reported = None;
    loop {
        if let Some(readback) = latest_telink(state) {
            if telink_is_fresh(&readback, since, seen) {
                seen = Some(readback.seq);
                if mesh::telink::readback_matches(readback.state.intensity, level) {
                    return Ok(readback);
                }
                reported = Some(readback.state.intensity);
            }
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(match reported {
                Some(value) => {
                    format!("lamp reports {value}/1000 instead of the requested {level}")
                }
                None => telink_timeout_error(state),
            });
        }
        thread::sleep(STATUS_POLL.min(remaining));
    }
}

/// What to do when a brightness write's fate is unknown.
///
/// Never a repeat: a repeated set is a second change, while a read says what the
/// lamp actually did with the first.
const UNKNOWN_WRITE_ADVICE: &str =
    "read the lamp with get_intensity instead of repeating the set";

/// The error for a brightness write that did not get a confirmed `Success`.
///
/// `None` means the stack reported `Success`. The two failures are worded
/// differently because they are different facts: one says the frame never left
/// the process, the other says its fate is unknown and only a fresh read can
/// tell what happened.
fn brightness_write_failure(outcome: &WriteOutcome) -> Option<String> {
    match outcome {
        WriteOutcome::Sent => None,
        WriteOutcome::NotSent(reason) => Some(format!(
            "brightness write not applied: the call was refused before the frame was sent: \
             {reason}"
        )),
        WriteOutcome::InDoubt(reason) => Some(format!(
            "brightness write outcome unknown: {reason}; the frame may have reached the lamp - \
             {UNKNOWN_WRITE_ADVICE}"
        )),
    }
}

/// The same distinction for a status request, which is a read and may be asked
/// again: a frame whose fate is unknown is not reported as never sent either.
fn status_request_failure(outcome: &WriteOutcome) -> Option<String> {
    match outcome {
        WriteOutcome::Sent => None,
        WriteOutcome::NotSent(reason) => Some(format!("status request not sent: {reason}")),
        WriteOutcome::InDoubt(reason) => Some(format!("status request outcome unknown: {reason}")),
    }
}

/// Sends a Telink status request and waits for the answer, inside `deadline`.
///
/// `expected == None` returns the first fresh status (`get_intensity`,
/// `get_sleep`); `Some(level)` returns only a status that reports that level
/// (`set_intensity`). A lost status request is retried once, and only while the
/// remaining budget can still carry a whole attempt; a request that went
/// through but is answered with another level is a mismatch.
fn request_telink_status(
    lamp: &mut Lamp,
    creds: &Credentials,
    sequence: &mut u32,
    state: &Arc<Mutex<LampState>>,
    deadline: Instant,
    expected: Option<u16>,
    verbose: bool,
) -> Result<TelinkReadback, String> {
    let mut last_error = telink_timeout_error(state);
    for attempt in 0..TELINK_STATUS_ATTEMPTS {
        let Some(remaining) = operation_budget(deadline) else {
            return Err(format!(
                "{last_error}: the reply deadline passed before another status request could \
                 be sent"
            ));
        };
        if attempt > 0 {
            if !retry_allowed(remaining) {
                break;
            }
            if verbose {
                eprintln!(
                    "[ble] retrying the Telink status request, {remaining:?} of budget left"
                );
            }
        }
        let wait = status_wait(remaining);
        // Freshness starts at the write that is about to go out, not at the
        // command: an unsolicited status the lamp emitted while the brightness
        // frame was in flight must not be mistaken for the answer. Taking the
        // baseline before the request (not after) still keeps an answer that
        // arrives while the request itself is being written.
        let since = Instant::now();
        let baseline = latest_telink(state).map(|readback| readback.seq);
        let frame = mesh::telink::access_payload(&mesh::telink::status_request());
        let outcome = lamp.write_access_within(creds, &frame, sequence, remaining);
        if let Some(error) = status_request_failure(&outcome) {
            // A status request is a read, so asking again is harmless; the
            // failure only becomes the reported error when no attempt is left.
            last_error = error;
            continue;
        }
        // The wait is capped by what is left *after* the write, so the answer
        // cannot be awaited past the reply the tray expects.
        let left = operation_budget(deadline).unwrap_or_default();
        let until = Instant::now() + status_wait(left.min(wait));
        let outcome = match expected {
            Some(level) => wait_for_telink_brightness(state, since, baseline, level, until),
            None => wait_for_fresh_telink(state, since, baseline, until)
                .ok_or_else(|| telink_timeout_error(state)),
        };
        match outcome {
            Ok(readback) => return Ok(readback),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

/// One brightness frame and its readback, inside the command's `deadline`.
///
/// Every step asks for the budget again, so a GATT write that would start after
/// the reply is due is not sent at all. The error keeps three outcomes apart:
/// a frame the call refused, a frame whose fate is unknown, and a frame that
/// went out but was not confirmed by a readback.
fn apply_telink_brightness(
    lamp: &mut Lamp,
    creds: &Credentials,
    sequence: &mut u32,
    state: &Arc<Mutex<LampState>>,
    level: u16,
    deadline: Instant,
    verbose: bool,
) -> Result<u16, String> {
    let frame = mesh::telink::access_payload(&mesh::telink::brightness(level));
    if verbose {
        eprintln!(
            "[ble] telink brightness {}",
            frame
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
    }
    let Some(remaining) = operation_budget(deadline) else {
        return Err(
            "brightness write not applied: the reply deadline passed before it could be sent"
                .to_string(),
        );
    };
    let outcome = lamp.write_access_within(creds, &frame, sequence, remaining);
    if let Some(error) = brightness_write_failure(&outcome) {
        // Never retried: a second brightness frame is a change nobody asked for,
        // and an unknown outcome is what a fresh get answers.
        return Err(error);
    }
    if !lamp.is_connected() {
        return Err(format!(
            "brightness write outcome unknown: the connection was gone right after the write; \
             {UNKNOWN_WRITE_ADVICE}"
        ));
    }
    // Give the lamp a moment to take the write before asking for its state, as
    // the other channels do, but never past the budget.
    let pause = Duration::from_millis(60).min(operation_budget(deadline).unwrap_or_default());
    thread::sleep(pause);
    request_telink_status(lamp, creds, sequence, state, deadline, Some(level), verbose)
        .map(|readback| readback.state.intensity)
        .map_err(|error| format!("brightness write sent but not confirmed: {error}"))
}

fn ble_worker(
    creds: Arc<Credentials>,
    rx: Receiver<Command>,
    ready: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    verbose: bool,
    modes: Modes,
) {
    // The same destination guard main applies, at the one place that could open
    // a GATT session: a non-unicast destination must cost no BLE operation at
    // all, the vendor steps included. A refused mode combination cannot reach
    // the worker any more, because `Flags::modes` drops it before it is built.
    if let Some(error) = destination_error(creds.device.address) {
        eprintln!("[ble] {error}");
        if let Ok(mut guard) = last_error.lock() {
            *guard = Some(error.clone());
        }
        while let Ok(command) = rx.try_recv() {
            command.reject(&error);
        }
        return;
    }
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        );
    }
    let state: Arc<Mutex<LampState>> = Arc::new(Mutex::new(LampState::default()));
    let mut sequence = match load_sequence() {
        Ok(value) => value,
        Err(error) => {
            eprintln!("[ble] sequence counter: {error}");
            return;
        }
    };

    loop {
        ready.store(false, Ordering::Relaxed);
        eprintln!("[ble] connecting ...");
        let mut lamp = match Lamp::connect(&creds, state.clone(), modes, verbose) {
            Ok(lamp) => lamp,
            Err(error) => {
                eprintln!("[ble] {error}");
                if let Ok(mut guard) = last_error.lock() {
                    *guard = Some(error.clone());
                }
                while let Ok(command) = rx.try_recv() {
                    command.reject(&error);
                }
                thread::sleep(Duration::from_secs(4));
                continue;
            }
        };
        // The fixture's Mesh Proxy forwards only PDUs whose source is on its
        // filter list. Amaran Desktop installs that list itself right after
        // connecting (ConfigService.set_proxy_filter: Set Filter Type -> Add
        // Addresses). Without it our frames reach the lamp but its replies never
        // come back, which is exactly `get_intensity` returning null. Measured
        // against the desktop bundle, ADR 0006.
        if let Err(error) = lamp.apply_proxy_filter(&creds, &mut sequence, verbose) {
            eprintln!("[ble] proxy filter: {error}");
            if verbose {
                eprintln!("[ble] continuing without an explicit filter");
            }
        }

        // Binding has to come after the filter: the bind status is a network PDU
        // addressed to our source, so it is dropped until the whitelist names us.
        if modes.vendor_bind {
            let payload = mesh::config_vendor_model_app_bind(
                creds.device.address,
                0,
                mesh::vendor::COMPANY_ID,
                0x0000,
            );
            match lamp.write_config(&creds, &payload, &mut sequence) {
                Ok(()) => {
                    if verbose {
                        eprintln!("[ble] vendor model app bind sent");
                    }
                }
                Err(error) => eprintln!("[ble] vendor model app bind: {error}"),
            }
            thread::sleep(Duration::from_millis(300));
        }

        // One-off sweep over the vendor command space on the selector the
        // fixture answers on. Every reply is logged by handle_notification, so a
        // command that is real shows up as a status other than 82 04 / 82 08 /
        // c4 11 02 00. Diagnostics only: never runs unless asked, and the flag is
        // read once at start-up, together with every other mode.
        if modes.vendor_probe {
            eprintln!(
                "[probe] sweeping vendor bodies on selector {:#04x}",
                mesh::vendor::VENDOR_SELECTOR
            );
            for command in 0u16..=255 {
                let body = [command as u8, 0x00];
                let frame = mesh::vendor::access_payload(mesh::vendor::VENDOR_SELECTOR, &body);
                if let Err(error) = lamp.write_access(&creds, &frame, &mut sequence) {
                    eprintln!("[probe] {command:#04x}: {error}");
                    break;
                }
                thread::sleep(Duration::from_millis(140));
            }
            eprintln!("[probe] sweep done");
        }

        ready.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = last_error.lock() {
            *guard = None;
        }

        loop {
            let received = match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => {
                    if !lamp.is_connected() {
                        eprintln!("[ble] connection lost");
                        break;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if received.is_expired() {
                received.reject("command expired");
                continue;
            }
            match received.kind {
                CommandKind::SetLevel { level, reply } => {
                    // Only the newest queued level matters; older ones are stale.
                    let mut level = level;
                    let mut reply = reply;
                    while let Ok(next) = rx.try_recv() {
                        match next.kind {
                            CommandKind::SetLevel {
                                level: newer,
                                reply: newer_reply,
                            } if !next.is_expired() => {
                                let _ = reply.send(Err("superseded".to_string()));
                                level = newer;
                                reply = newer_reply;
                            }
                            other => match other {
                                CommandKind::SetLevel { reply: stale, .. }
                                | CommandKind::GetLevel { reply: stale } => {
                                    let _ = stale.send(Err("superseded".to_string()));
                                }
                                CommandKind::SetOnOff { reply: stale, .. }
                                | CommandKind::GetOnOff { reply: stale } => {
                                    let _ = stale.send(Err("superseded".to_string()));
                                }
                            },
                        }
                    }

                    // Brightness-only mode: one brightness frame, one readback.
                    // Nothing else is written, so a level of 0 dims the lamp
                    // instead of putting it to sleep. Both the write and the
                    // readback run inside the deadline this command was enqueued
                    // with, so no frame goes out after the tray stopped waiting.
                    if modes.telink_brightness {
                        let result = apply_telink_brightness(
                            &mut lamp,
                            &creds,
                            &mut sequence,
                            &state,
                            level,
                            received.deadline,
                            verbose,
                        );
                        let _ = reply.send(result);
                        continue;
                    }

                    let tid = sequence as u8;
                    let previous_on = state.lock().ok().and_then(|state| state.on);
                    let mut result: Result<u16, String> = Ok(level);
                    if level == 0 {
                        if let Err(error) = lamp
                            .write_access(&creds, &level_payload(0, tid, modes.lightness), &mut sequence)
                        {
                            result = Err(error);
                        }
                        if result.is_ok() && previous_on != Some(false) {
                            if let Err(error) = lamp.write_access(
                                &creds,
                                &onoff_payload(false, tid.wrapping_add(1)),
                                &mut sequence,
                            ) {
                                result = Err(error);
                            }
                        }
                    } else {
                        if previous_on != Some(true) {
                            if let Err(error) =
                                lamp.write_access(&creds, &onoff_payload(true, tid), &mut sequence)
                            {
                                result = Err(error);
                            }
                        }
                        if result.is_ok() {
                            if let Err(error) = lamp.write_access(
                                &creds,
                                &level_payload(level, tid.wrapping_add(1), modes.lightness),
                                &mut sequence,
                            ) {
                                result = Err(error);
                            }
                        }
                    }
                    // Vendor channel: the fixture's output is driven by the
                    // Telink light payload, not by Generic Level (ADR 0007).
                    // Best effort: a rejection here must not fail the request,
                    // because the standard write above is already applied.
                    if result.is_ok() && modes.vendor {
                        let selector = vendor_selector();
                        let bodies = vendor_bodies(level);
                        let frames: Vec<Vec<u8>> = bodies
                            .into_iter()
                            .map(|body| mesh::vendor::access_payload(selector, &body))
                            .collect();
                        for frame in frames {
                            if verbose {
                                eprintln!(
                                    "[ble] vendor write {}",
                                    frame
                                        .iter()
                                        .map(|byte| format!("{byte:02x}"))
                                        .collect::<String>()
                                );
                            }
                            if let Err(error) =
                                lamp.write_access(&creds, &frame, &mut sequence)
                            {
                                eprintln!("[ble] vendor write: {error}");
                                break;
                            }
                            thread::sleep(Duration::from_millis(80));
                        }
                    }
                    // Telink 0x26 channel: the fixture answers this opcode and
                    // ignores the SIG Generic writes above for its emitter
                    // (`mesh::telink`). Opt-in while it is being validated.
                    if result.is_ok() && modes.telink {
                        let frames = [
                            telink_frame(&mesh::telink::on_off(level > 0)),
                            telink_frame(&mesh::telink::brightness(level)),
                        ];
                        for frame in frames {
                            if verbose {
                                eprintln!(
                                    "[ble] telink write {}",
                                    frame
                                        .iter()
                                        .map(|byte| format!("{byte:02x}"))
                                        .collect::<String>()
                                );
                            }
                            if let Err(error) = lamp.write_access(&creds, &frame, &mut sequence) {
                                eprintln!("[ble] telink write: {error}");
                                break;
                            }
                            thread::sleep(Duration::from_millis(80));
                        }
                    }
                    if result.is_ok() {
                        if let Ok(mut guard) = state.lock() {
                            guard.level = Some(level);
                            guard.on = Some(level > 0);
                            guard.updated = Some(Instant::now());
                        }
                        if !lamp.is_connected() {
                            result = Err("connection lost while writing".to_string());
                        }
                    }
                    let _ = reply.send(result);
                }
                CommandKind::GetLevel { reply } => {
                    // Brightness-only mode: the level comes from a Telink status
                    // of this lamp, never from the SIG Level Status (which the
                    // fixture answers with "unknown" or a stale echo).
                    if modes.telink_brightness {
                        let result = request_telink_status(
                            &mut lamp,
                            &creds,
                            &mut sequence,
                            &state,
                            received.deadline,
                            None,
                            verbose,
                        )
                        .map(|readback| readback.state.intensity);
                        let _ = reply.send(result);
                        continue;
                    }
                    let since = Instant::now();
                    // Ask on the Telink channel first: it is the layer that
                    // owns the physical output, and a reply here is the only
                    // objective sign that the fixture implements `0x26`.
                    if modes.telink {
                        let frame = telink_frame(&mesh::telink::status_request());
                        if let Err(error) = lamp.write_access(&creds, &frame, &mut sequence) {
                            eprintln!("[ble] telink status request: {error}");
                        }
                        thread::sleep(Duration::from_millis(120));
                    }
                    // Light Lightness Get (`0x4B`) when the lightness channel
                    // drives the writes; otherwise Generic Level Get.
                    let get_payload = if modes.lightness {
                        vec![0x4B]
                    } else {
                        OP_LEVEL_GET.to_vec()
                    };
                    if verbose {
                        eprintln!(
                            "[ble] get {}",
                            get_payload
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        );
                    }
                    let result = match lamp.write_access(&creds, &get_payload, &mut sequence) {
                        Ok(()) => match wait_for_level(&state, since) {
                            Some(level) => Ok(level),
                            None => Err("no Level Status from the lamp".to_string()),
                        },
                        Err(error) => Err(error),
                    };
                    let _ = reply.send(result);
                }
                CommandKind::SetOnOff { on, reply } => {
                    let tid = sequence as u8;
                    let since = Instant::now();
                    let result = if let Err(error) =
                        lamp.write_access(&creds, &onoff_payload(on, tid), &mut sequence)
                    {
                        Err(error)
                    } else if !lamp.is_connected() {
                        Err("connection lost while writing".to_string())
                    } else {
                        match wait_for_onoff_matching(&state, since, on) {
                            Some(reported) => Ok(!reported),
                            None => Err(format!(
                                "lamp did not reach the requested OnOff state (wanted on={on})"
                            )),
                        }
                    };
                    let _ = reply.send(result);
                }
                CommandKind::GetOnOff { reply } => {
                    // Brightness-only mode: sleep is the confirmed awake bit of a
                    // fresh Telink status. It is deliberately not derived from a
                    // level of 0 - this fixture is awake *at* 0 %, and its SIG
                    // OnOff status says "off" at the same time.
                    //
                    // Open question: `set_sleep` keeps its existing semantics
                    // and still writes SIG Generic OnOff, so in this mode the
                    // writer and this reader sit on two different planes. Moving
                    // `set_sleep` to the Telink `0x26` on/off frame needs a
                    // hardware check that the lamp's awake bit follows it (the
                    // Telink `get_sleep` agreement); until then nothing is
                    // changed.
                    if modes.telink_brightness {
                        let result = request_telink_status(
                            &mut lamp,
                            &creds,
                            &mut sequence,
                            &state,
                            received.deadline,
                            None,
                            verbose,
                        )
                        .map(|readback| !readback.state.awake);
                        let _ = reply.send(result);
                        continue;
                    }
                    let since = Instant::now();
                    let result = match lamp.write_access(&creds, &OP_ONOFF_GET, &mut sequence) {
                        Ok(()) => match wait_for_onoff(&state, since) {
                            Some(on) => Ok(!on),
                            None => Err("no OnOff Status from the lamp".to_string()),
                        },
                        Err(error) => Err(error),
                    };
                    let _ = reply.send(result);
                }
            }
        }
    }
}

/// Vendor opcode selector: the bundle's base opcode by default, overridable so
/// a sweep can try every value without a rebuild.
/// Bodies to send on the vendor channel.
///
/// The fixture accepts the vendor opcode (selector 0x02) but has never acted on
/// the Telink-shaped body, so the layout is still a hypothesis. `AMARAN_BRIDGE_VENDOR_BODY`
/// selects a candidate shape so each can be tried against the lamp without a
/// rebuild: `telink` (default), `id-level` (command id first) or `raw` (plain
/// little-endian level).
fn vendor_bodies(level: u16) -> Vec<Vec<u8>> {
    let shape = std::env::var("AMARAN_BRIDGE_VENDOR_BODY").unwrap_or_default();
    let value = level.min(1000);
    match shape.trim() {
        "id-level" => vec![
            vec![mesh::vendor::SLEEP, u8::from(level > 0)],
            {
                let mut body = vec![mesh::vendor::BRIGHTNESS];
                body.extend_from_slice(&value.to_le_bytes());
                body
            },
        ],
        "raw" => vec![value.to_le_bytes().to_vec()],
        _ => vec![
            // `sleep_packet(on)` writes "sleeping" when `on` is false, so the
            // argument is "the lamp should be lit", not "the lamp is off".
            // Passing `level == 0` inverted it: every brightness change sent
            // sleep=1 and the fixture went dark (observed live).
            mesh::vendor::sleep_packet(level > 0),
            mesh::vendor::brightness_packet(level),
        ],
    }
}

/// Reads a boolean flag. One parser for every flag: `1`, `true`, `yes` and `on`
/// in any case, with surrounding whitespace ignored, and everything else off.
fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| parse_flag_value(&value))
}

fn parse_flag_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Every boolean mode flag, resolved once at start-up.
///
/// Resolved on the main thread before any credential or BLE work and handed to
/// the worker, so a live process cannot run two halves of the configuration from
/// two reads of the same variable.
#[derive(Clone, Copy, Debug, Default)]
struct Flags {
    /// Telink `0x26` channel on the legacy `SetLevel` path.
    telink: bool,
    /// Telink brightness-only mode (`AMARAN_BRIDGE_TELINK_BRIGHTNESS=1`).
    ///
    /// `set_intensity` becomes exactly one Telink `0x26` brightness frame — no
    /// Generic OnOff, no Generic Level/Light Lightness, no vendor body, no sleep,
    /// no CCT — and is reported as applied only after a fresh `0x26` status from
    /// this lamp reports the requested level. `get_intensity` reads the same
    /// status plane and `get_sleep` its awake bit, because the SIG OnOff status
    /// of this fixture contradicts the Telink one. `set_sleep` keeps its existing
    /// path.
    ///
    /// Why: the old `SetLevel` could only change brightness by also writing OnOff
    /// and (with `AMARAN_BRIDGE_TELINK=1`) a sleep payload, so a `set_intensity(0)`
    /// put the lamp to sleep instead of dimming it (2026-12-01 evidence, §7).
    telink_brightness: bool,
    /// Light Lightness writes on the legacy path.
    lightness: bool,
    /// Vendor model writes on the legacy path.
    vendor: bool,
    /// One-off vendor model bind after connecting.
    vendor_bind: bool,
    /// One-off 256-frame sweep of the vendor command space after connecting.
    vendor_probe: bool,
}

impl Flags {
    fn from_env() -> Self {
        Self {
            telink: env_flag("AMARAN_BRIDGE_TELINK"),
            telink_brightness: env_flag("AMARAN_BRIDGE_TELINK_BRIGHTNESS"),
            lightness: env_flag("AMARAN_BRIDGE_LIGHTNESS"),
            vendor: env_flag("AMARAN_BRIDGE_VENDOR"),
            vendor_bind: env_flag("AMARAN_BRIDGE_BIND_VENDOR"),
            vendor_probe: env_flag("AMARAN_BRIDGE_PROBE_VENDOR"),
        }
    }

    /// The production gate: the modes this run actually uses.
    ///
    /// Everything downstream - the connect path, the notification filter and the
    /// command loop - is handed a `Modes`, never these requested flags, so what
    /// start-up reports as ignored and what is written to the lamp cannot drift
    /// apart. Brightness-only mode zeroes every other channel by construction
    /// instead of each command having to remember to skip it, which is exactly
    /// how a refused vendor bind still went out while the log said "ignored".
    fn modes(&self) -> Modes {
        if self.telink_brightness {
            return Modes {
                telink_brightness: true,
                ..Modes::default()
            };
        }
        Modes {
            telink: self.telink,
            telink_brightness: false,
            lightness: self.lightness,
            vendor: self.vendor,
            vendor_bind: self.vendor_bind,
            vendor_probe: self.vendor_probe,
        }
    }

    /// The requested flags `modes` dropped, in report order.
    ///
    /// Derived by comparing the two sets, so the report follows the gate instead
    /// of being a second list that can disagree with it.
    fn ignored(&self, modes: &Modes) -> Vec<&'static str> {
        [
            ("AMARAN_BRIDGE_TELINK", self.telink, modes.telink),
            ("AMARAN_BRIDGE_LIGHTNESS", self.lightness, modes.lightness),
            ("AMARAN_BRIDGE_VENDOR", self.vendor, modes.vendor),
            ("AMARAN_BRIDGE_BIND_VENDOR", self.vendor_bind, modes.vendor_bind),
            (
                "AMARAN_BRIDGE_PROBE_VENDOR",
                self.vendor_probe,
                modes.vendor_probe,
            ),
        ]
        .into_iter()
        .filter(|(_, requested, effective)| *requested && !*effective)
        .map(|(name, _, _)| name)
        .collect()
    }

    /// The combination this bridge refuses to run, if any.
    ///
    /// Brightness-only mode reports a brightness change as applied only after a
    /// matching readback; the vendor sweep writes 256 frames to the same lamp
    /// and would invalidate every confirmation around it. Refused, not silently
    /// ignored: whoever asked for the sweep has to learn that it did not run.
    fn conflict(&self) -> Option<String> {
        if self.telink_brightness && self.vendor_probe {
            return Some(
                "AMARAN_BRIDGE_PROBE_VENDOR cannot run with AMARAN_BRIDGE_TELINK_BRIGHTNESS: \
                 the sweep writes 256 frames to the lamp and would invalidate every verified \
                 brightness readback"
                    .to_string(),
            );
        }
        None
    }
}

/// The modes one run is allowed to use, resolved once from `Flags`.
///
/// The worker and the connect path only ever see this type, so a mode that the
/// gate dropped cannot be reached by a later command: there is no field to read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Modes {
    telink: bool,
    telink_brightness: bool,
    lightness: bool,
    vendor: bool,
    vendor_bind: bool,
    vendor_probe: bool,
}

/// How the 10-byte Telink packet is framed. The reference implementations put it
/// behind the one-octet opcode `0x26`; the fixture may instead want the same
/// packet inside the 3-octet vendor opcode our vendor channel already used.
/// `AMARAN_BRIDGE_TELINK_ENCAP=vendor` selects that form for a live comparison.
fn telink_frame(packet: &[u8; 10]) -> Vec<u8> {
    match std::env::var("AMARAN_BRIDGE_TELINK_ENCAP").as_deref() {
        Ok("vendor") => mesh::vendor::access_payload(vendor_selector(), packet),
        _ => mesh::telink::access_payload(packet),
    }
}

fn vendor_selector() -> u16 {
    let Ok(value) = std::env::var("AMARAN_BRIDGE_VENDOR_SEL") else {
        return mesh::vendor::VENDOR_SELECTOR;
    };
    let trimmed = value.trim();
    let parsed = if let Some(hex) = trimmed.strip_prefix("0x") {
        u16::from_str_radix(hex, 16)
    } else {
        trimmed.parse()
    };
    match parsed {
        Ok(selector) => selector & 0x3F,
        Err(_) => mesh::vendor::VENDOR_SELECTOR,
    }
}

/// A brightness write for the legacy path.
///
/// `lightness` switches it to Light Lightness Set (`0x4C`, the `0x1300` server in
/// the fixture's composition data): the bridge has only ever driven Generic Level
/// (`0x82 0x07`), which the fixture acknowledges without gating its emitter.
fn level_payload(level: u16, tid: u8, lightness: bool) -> Vec<u8> {
    // Light Lightness Set carries present + TID, same shape as Generic Level Set
    // but addressed to the `0x1300` server.
    if lightness {
        let mut payload = vec![0x4C];
        payload.extend_from_slice(&(level as i16).to_le_bytes());
        payload.push(tid);
        return payload;
    }
    let mut payload = vec![0x82, OP_LEVEL_SET];
    payload.extend_from_slice(&(level as i16).to_le_bytes());
    payload.push(tid);
    payload
}

fn onoff_payload(on: bool, tid: u8) -> Vec<u8> {
    // Generic OnOff Set carries present, target and transition time. The fixture
    // answers an abbreviated `[present][tid]` form with a status that still says
    // present=0, so the full shape is what actually switches the output.
    let target = u8::from(on);
    vec![0x82, OP_ONOFF_SET, target, tid, target, 0x00]
}

// ---------- provisioning ----------

const PROVISIONING_SERVICE: &str = "00001827-0000-1000-8000-00805f9b34fb";
const PROVISIONING_DATA_IN: &str = "00002adb-0000-1000-8000-00805f9b34fb";
const PROVISIONING_DATA_OUT: &str = "00002adc-0000-1000-8000-00805f9b34fb";

/// One GATT link with a notify channel feeding a plain receiver.
struct GattLink {
    #[allow(dead_code)]
    device: BluetoothLEDevice,
    _session: GattSession,
    data_in: GattCharacteristic,
    #[allow(dead_code)]
    data_out: GattCharacteristic,
    _handler: TypedEventHandler<GattCharacteristic, GattValueChangedEventArgs>,
}

impl GattLink {
    fn open(
        mac: &str,
        service_uuid: &str,
        in_uuid: &str,
        out_uuid: &str,
        frames: std::sync::mpsc::Sender<Vec<u8>>,
        verbose: bool,
    ) -> Result<Self, String> {
        let address = mac_to_address(mac);
        let device = wait_op(
            &BluetoothLEDevice::FromBluetoothAddressAsync(address)
                .map_err(|error| format!("BluetoothLEDevice: {error}"))?,
            Duration::from_secs(10),
        )
        .map_err(|error| format!("open device: {error}"))?;

        let device_id = device
            .BluetoothDeviceId()
            .map_err(|error| format!("device id: {error}"))?;
        let session = wait_op(
            &GattSession::FromDeviceIdAsync(&device_id)
                .map_err(|error| format!("GattSession: {error}"))?,
            Duration::from_secs(10),
        )
        .map_err(|error| format!("gatt session: {error}"))?;
        let _ = session.SetMaintainConnection(true);

        let services = collect_services(&device)?;
        let service = services
            .iter()
            .find(|service| {
                service
                    .Uuid()
                    .is_ok_and(|value| uuid_matches(value, service_uuid))
            })
            .cloned()
            .ok_or_else(|| {
                format!(
                    "service {service_uuid} not exposed: the fixture is not advertising it \
                     (provisioning needs an unprovisioned fixture)"
                )
            })?;

        let characteristics = collect_characteristics(&service)?;
        let data_in = pick(&characteristics, in_uuid)
            .ok_or_else(|| format!("characteristic {in_uuid} missing"))?;
        let data_out = pick(&characteristics, out_uuid)
            .ok_or_else(|| format!("characteristic {out_uuid} missing"))?;

        let notify = frames.clone();
        let handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
            move |_sender, args| {
                if let Some(event) = &*args {
                    if let Ok(buffer) = event.CharacteristicValue() {
                        if let Ok(bytes) = read_buffer(&buffer) {
                            let _ = notify.send(bytes);
                        }
                    }
                }
                Ok(())
            },
        );
        data_out
            .ValueChanged(&handler)
            .map_err(|error| format!("subscribe: {error}"))?;

        let status = wait_op(
            &data_out
                .WriteClientCharacteristicConfigurationDescriptorAsync(
                    GattClientCharacteristicConfigurationDescriptorValue::Notify,
                )
                .map_err(|error| format!("notify config: {error}"))?,
            Duration::from_secs(10),
        )
        .map_err(|error| format!("notify enable: {error}"))?;
        if status != GattCommunicationStatus::Success {
            return Err("could not enable notifications".to_string());
        }
        if verbose {
            eprintln!("[prov] link up on {service_uuid}");
        }

        Ok(Self {
            device,
            _session: session,
            data_in,
            data_out,
            _handler: handler,
        })
    }

    fn write(&self, frame: &[u8], verbose: bool) -> Result<(), String> {
        let writer = DataWriter::new().map_err(|error| error.to_string())?;
        writer.WriteBytes(frame).map_err(|error| error.to_string())?;
        let buffer = writer.DetachBuffer().map_err(|error| error.to_string())?;
        let status = wait_op(
            &self
                .data_in
                .WriteValueWithOptionAsync(&buffer, GattWriteOption::WriteWithoutResponse)
                .map_err(|error| format!("write: {error}"))?,
            Duration::from_secs(5),
        )
        .map_err(|error| format!("write async: {error}"))?;
        if status != GattCommunicationStatus::Success {
            return Err(format!("write rejected: {status:?}"));
        }
        if verbose {
            eprintln!("[prov] tx {} bytes", frame.len());
        }
        Ok(())
    }

    fn write_pdu(&self, pdu: &[u8], verbose: bool) -> Result<(), String> {
        for frame in amaran_tray::provision::segment(pdu, 20) {
            self.write(&frame, verbose)?;
            thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    }
}

struct ProvisionedLamp {
    net_key: Key,
    app_key: Key,
    device_key: Key,
    unicast: u16,
}

fn random_key() -> Result<Key, String> {
    let mut key = [0u8; 16];
    getrandom::getrandom(&mut key).map_err(|error| format!("rng: {error}"))?;
    Ok(key)
}

/// Runs the full PB-GATT provisioning session against an unprovisioned fixture.
fn provision_lamp(mac: &str, unicast: u16, verbose: bool) -> Result<ProvisionedLamp, String> {
    let net_key = random_key()?;
    let app_key = random_key()?;

    let (tx, rx) = std::sync::mpsc::channel();
    let link = GattLink::open(
        mac,
        PROVISIONING_SERVICE,
        PROVISIONING_DATA_IN,
        PROVISIONING_DATA_OUT,
        tx,
        verbose,
    )?;

    let mut session = amaran_tray::provision::Session::new(amaran_tray::provision::SessionConfig {
        net_key,
        net_index: 0,
        iv_index: 0,
        unicast,
    })?;
    let mut reassembler = amaran_tray::provision::Reassembler::default();

    link.write_pdu(&session.invite(), verbose)?;
    if verbose {
        eprintln!("[prov] invite sent");
    }

    loop {
        let frame = rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| "fixture stopped answering during provisioning".to_string())?;
        let Some(pdu) = reassembler.push(&frame) else {
            continue;
        };
        if verbose {
            eprintln!("[prov] rx {} bytes (opcode {:#04x})", pdu.len(), pdu[0]);
        }
        match session.handle(&pdu)? {
            amaran_tray::provision::Step::Send(pdus) => {
                for pdu in pdus {
                    link.write_pdu(&pdu, verbose)?;
                }
            }
            amaran_tray::provision::Step::Complete { device_key } => {
                if verbose {
                    eprintln!("[prov] fixture accepted the network");
                }
                return Ok(ProvisionedLamp {
                    net_key,
                    app_key,
                    device_key,
                    unicast,
                });
            }
            amaran_tray::provision::Step::Fail(code) => {
                return Err(format!("fixture refused provisioning: reason {code:#04x}"))
            }
        }
    }
}


/// After provisioning, the fixture only knows the network key: the application
/// key must be added and bound to the models the bridge drives, otherwise every
/// on/off and level command is silently dropped at the access layer.
fn configure_lamp(
    mac: &str,
    provisioned: &ProvisionedLamp,
    verbose: bool,
) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let link = GattLink::open(mac, PROXY_SERVICE, PROXY_DATA_IN, PROXY_DATA_OUT, tx, verbose)?;

    let mut sequence = load_sequence()?;
    let send = |payload: &[u8], sequence: &mut u32| -> Result<(), String> {
        let message = AccessMessage {
            net_key: &provisioned.net_key,
            key: &provisioned.device_key,
            seq: *sequence,
            src: source_address(),
            dst: provisioned.unicast,
            ttl: TTL,
            iv_index: IV_INDEX,
            app_key: false,
            aad: None,
        };
        *sequence = sequence.wrapping_add(1) & 0x00FF_FFFF;
        let packet = mesh::build_access(&message, payload);
        let mut frame = Vec::with_capacity(packet.len() + 1);
        frame.push(0x00);
        frame.extend_from_slice(&packet);
        link.write(&frame, verbose)
    };

    thread::sleep(Duration::from_secs(1));

    let add_key = mesh::config_appkey_add(0, 0, &provisioned.app_key);
    send(&add_key, &mut sequence)?;
    if verbose {
        eprintln!("[prov] sent Config AppKey Add");
    }
    wait_for_status(&rx, provisioned, 0x8005, verbose)?;

    for model in [0x0000u16, 0x0002] {
        let bind = mesh::config_model_app_bind(provisioned.unicast, 0, model);
        send(&bind, &mut sequence)?;
        if verbose {
            eprintln!("[prov] sent Model App Bind for model {model:#06x}");
        }
        // Opcode numbering inside the Configuration block differs across
        // implementations, so a missing answer is not fatal here: control is
        // verified afterwards with the new application key.
        let _ = wait_for_status(&rx, provisioned, 0x801F, false);
    }

    Ok(())
}

/// Waits for a status message with the given opcode, decrypting with the device
/// key (config model) or the application key.
fn wait_for_status(
    frames: &std::sync::mpsc::Receiver<Vec<u8>>,
    provisioned: &ProvisionedLamp,
    expected: u16,
    verbose: bool,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let Ok(frame) = frames.recv_timeout(Duration::from_millis(250)) else {
            continue;
        };
        if frame.is_empty() || frame[0] & 0x3F != 0x00 {
            continue;
        }
        let Ok(pdu) = mesh::parse_network(&provisioned.net_key, &frame[1..], IV_INDEX) else {
            continue;
        };
        if pdu.ctl {
            continue;
        }
        let Some(transport) = mesh::parse_transport(&pdu.transport) else {
            continue;
        };
        if transport.segmented {
            continue;
        }
        let key = if transport.app_key {
            &provisioned.app_key
        } else {
            &provisioned.device_key
        };
        let Some(access) = mesh::decrypt_access(
            key,
            &transport.payload,
            pdu.seq,
            pdu.src,
            pdu.dst,
            IV_INDEX,
            !transport.app_key,
        ) else {
            continue;
        };
        if access.len() >= 2 {
            let opcode = (u16::from(access[0]) << 8) | u16::from(access[1]);
            if verbose {
                eprintln!("[prov] status {opcode:#06x}: {:02x?}", &access[2..]);
            }
            if opcode == expected {
                return Ok(access);
            }
        }
    }
    Err(format!("no status {expected:#06x} from the fixture"))
}

struct Bridge {
    commands: Sender<Command>,
    creds: Arc<Credentials>,
    ready: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl Bridge {
    /// Deadline for the lamp to react, kept below the tray's 4 s socket timeout.
    const REPLY_TIMEOUT: Duration = Duration::from_millis(2500);

    fn not_ready(&self) -> String {
        match self.last_error.lock() {
            Ok(guard) => guard
                .clone()
                .unwrap_or_else(|| "bridge is not connected to the lamp yet".to_string()),
            Err(_) => "bridge is not connected to the lamp yet".to_string(),
        }
    }

    fn set_level(&self, level: u16) -> Result<u16, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::SetLevel { level, reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

    fn get_level(&self) -> Result<u16, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::GetLevel { reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

    fn set_sleep(&self, sleep: bool) -> Result<bool, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::SetOnOff { on: !sleep, reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

    fn get_sleep(&self) -> Result<bool, String> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(self.not_ready());
        }
        let (tx, rx) = channel();
        self.commands
            .send(Command {
                kind: CommandKind::GetOnOff { reply: tx },
                deadline: Instant::now() + Self::REPLY_TIMEOUT,
            })
            .map_err(|_| "bridge worker stopped".to_string())?;
        rx.recv_timeout(Self::REPLY_TIMEOUT)
            .map_err(|_| "lamp did not answer in time".to_string())?
    }

}

impl amaran_tray::bridge::LampApi for Bridge {
    fn set_level(&self, level: u16) -> Result<u16, String> {
        Bridge::set_level(self, level)
    }

    fn get_level(&self) -> Result<u16, String> {
        Bridge::get_level(self)
    }

    fn set_sleep(&self, sleep: bool) -> Result<bool, String> {
        Bridge::set_sleep(self, sleep)
    }

    fn get_sleep(&self) -> Result<bool, String> {
        Bridge::get_sleep(self)
    }

    fn device_id(&self) -> String {
        self.creds.device.node_id.clone()
    }

    fn device_name(&self) -> String {
        self.creds.device.name.clone()
    }
}

fn serve(port: u16, bridge: Arc<Bridge>, verbose: bool) -> Result<(), String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|error| {
        format!(
            "cannot bind 127.0.0.1:{port} ({error}). Amaran Desktop or another server may be running"
        )
    })?;
    if verbose {
        eprintln!("[ws] listening on 127.0.0.1:{port}");
    }
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("[ws] accept: {error}");
                continue;
            }
        };
        let bridge = bridge.clone();
        thread::spawn(move || {
            let mut socket = match tungstenite::accept(stream) {
                Ok(socket) => socket,
                Err(error) => {
                    eprintln!("[ws] handshake: {error}");
                    return;
                }
            };
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(text)) => {
                        let reply = amaran_tray::bridge::handle(bridge.as_ref(), &text);
                        if socket
                            .send(tungstenite::Message::Text(reply.to_string().into()))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => return,
                    Ok(_) => continue,
                }
            }
        });
    }
    Ok(())
}

fn main() {
    let mut port = 12345u16;
    let mut verbose = false;
    let mut args = env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--verbose" | "-v" => verbose = true,
            "--help" | "-h" => {
                println!(
                    "amaran-bridge [--port N] [--verbose]\n\n\
                     amaran-bridge --import-keys\n\
                     amaran-bridge --provision [--mac=<addr>] [--unicast=<addr>]\n\n\
                     Serves the Amaran Desktop WebSocket protocol v1 on 127.0.0.1:12345\n\
                     by controlling the lamp directly over Bluetooth LE mesh.\n\n\
                     --import-keys   copy credentials from Amaran Desktop's database\n\
                     --provision     provision an unprovisioned fixture into our network\n\
                                     (writes fresh credentials to bridge.json)\n\n\
                     Credentials: bridge.json next to the exe, or Amaran Desktop's database.\n\
                     Amaran Desktop must not hold the lamp at the same time."
                );
                return;
            }
            "--import-keys" => {
                match import_keys() {
                    Ok(path) => {
                        println!("credentials written to {}", path.display());
                        println!(
                            "the bridge now runs without Amaran Desktop; keep this file private"
                        );
                    }
                    Err(error) => {
                        eprintln!("amaran-bridge: {error}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            "--provision" => {
                let argv: Vec<String> = env::args().collect();
                let mac = argv
                    .iter()
                    .find_map(|argument| argument.strip_prefix("--mac=").map(str::to_string))
                    .unwrap_or_else(|| "A4:C1:38:52:77:C1".to_string());
                let unicast = argv
                    .iter()
                    .find_map(|argument| {
                        argument
                            .strip_prefix("--unicast=")
                            .and_then(|value| value.parse::<u16>().ok())
                    })
                    .unwrap_or(0x0002);
                println!("provisioning {mac} as unicast {unicast:#06x} ...");
                let provisioned = match provision_lamp(&mac, unicast, true) {
                    Ok(value) => value,
                    Err(error) => {
                        eprintln!("amaran-bridge: {error}");
                        std::process::exit(1);
                    }
                };
                println!("fixture joined our network; binding the application key ...");
                if let Err(error) = configure_lamp(&mac, &provisioned, true) {
                    eprintln!("amaran-bridge: binding failed: {error}");
                    eprintln!("the network key still works; retry with --provision if needed");
                }
                let path = exe_dir().join("bridge.json");
                let payload = serde_json::json!({
                    "net_key": hex_encode(&provisioned.net_key),
                    "app_key": hex_encode(&provisioned.app_key),
                    "device_key": hex_encode(&provisioned.device_key),
                    "mac": mac,
                    "node_address": provisioned.unicast,
                    "name": "amaran (provisioned by bridge)",
                });
                match serde_json::to_string_pretty(&payload)
                    .map_err(|error| error.to_string())
                    .and_then(|text| {
                        std::fs::write(&path, text).map_err(|error| error.to_string())
                    }) {
                    Ok(()) => {
                        println!("credentials written to {}", path.display());
                        println!("start the bridge without any arguments to control the lamp");
                    }
                    Err(error) => {
                        eprintln!("amaran-bridge: bridge.json: {error}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            "--port" => {
                if let Some(value) = args.next() {
                    port = value.parse().unwrap_or(port);
                }
            }
            other => {
                if let Some(value) = other.strip_prefix("--port=") {
                    port = value.parse().unwrap_or(port);
                }
            }
        }
    }
    if let Ok(value) = env::var("AMARAN_BRIDGE_PORT") {
        port = value.parse().unwrap_or(port);
    }

    // Every mode flag is read here, once, before any credential or BLE work,
    // and resolved into the one configuration this process runs: brightness-only
    // mode drops the legacy channels, the vendor bind and the sweep by
    // construction, the legacy modes pass through as asked. Conflicts are
    // refused rather than silently combined.
    let flags = Flags::from_env();
    if let Some(conflict) = flags.conflict() {
        eprintln!("amaran-bridge: {conflict}");
        std::process::exit(1);
    }
    let modes = flags.modes();
    for name in flags.ignored(&modes) {
        eprintln!(
            "[cfg] {name} is ignored: AMARAN_BRIDGE_TELINK_BRIGHTNESS writes only the \
             Telink 0x26 brightness frame"
        );
    }
    if modes.telink_brightness {
        // Values, not flags: report them whenever they are set at all.
        for name in [
            "AMARAN_BRIDGE_VENDOR_BODY",
            "AMARAN_BRIDGE_VENDOR_SEL",
            "AMARAN_BRIDGE_TELINK_ENCAP",
        ] {
            if env::var_os(name).is_some() {
                eprintln!(
                    "[cfg] {name} is ignored: AMARAN_BRIDGE_TELINK_BRIGHTNESS writes only the \
                     Telink 0x26 brightness frame"
                );
            }
        }
    }

    let creds = match credentials() {
        Ok(creds) => Arc::new(creds),
        Err(error) => {
            eprintln!("amaran-bridge: {error}");
            std::process::exit(1);
        }
    };
    // Before any GATT operation, the vendor sweep and the probe included: an
    // access message to anything but one lamp's unicast address cannot be
    // confirmed by that lamp's readback.
    if let Some(error) = destination_error(creds.device.address) {
        eprintln!("amaran-bridge: {error}");
        std::process::exit(1);
    }
    if modes.telink_brightness {
        // The source address is a measured prerequisite, never a default: the
        // proxy whitelist forwards statuses to 0x0001 only.
        if let Some(error) = brightness_source_error(env::var("AMARAN_BRIDGE_SRC").ok().as_deref()) {
            eprintln!("amaran-bridge: {error}");
            std::process::exit(1);
        }
        eprintln!(
            "[cfg] Telink brightness-only mode: one 0x26 brightness frame per change, \
             applied only after a fresh 0x26 readback of lamp {:04X} (source {:04X})",
            creds.device.address, BRIGHTNESS_SOURCE
        );
    }
    if verbose {
        eprintln!(
            "[cfg] lamp {} mac {} addr {:04X}",
            creds.device.name, creds.device.mac, creds.device.address
        );
    }

    // The vendor channel is opt-in: it addresses a model the bridge has not yet
    // proven on hardware (ADR 0007), so it never runs unless asked.
    if verbose && modes.vendor {
        eprintln!("[cfg] vendor light channel enabled");
    }

    let (commands, receiver) = channel();
    let ready = Arc::new(AtomicBool::new(false));
    let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let creds_for_ble = creds.clone();
    let ready_for_ble = ready.clone();
    let error_for_ble = last_error.clone();
    thread::spawn(move || {
        ble_worker(creds_for_ble, receiver, ready_for_ble, error_for_ble, verbose, modes)
    });

    let bridge = Arc::new(Bridge {
        commands,
        creds,
        ready,
        last_error,
    });
    if let Err(error) = serve(port, bridge, verbose) {
        eprintln!("amaran-bridge: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- destination guard ----------
    //
    // This is the check `write_access_within`, the worker start and main all run
    // before a GATT write, so its boundaries are what production refuses.

    #[test]
    fn only_a_unicast_address_may_be_the_destination() {
        for address in [0x0001u16, 0x0002, 0x00FF, 0x7FFE, 0x7FFF] {
            assert!(
                destination_error(address).is_none(),
                "{address:#06X} must be allowed"
            );
        }
        for address in [
            0x0000u16, 0x8000, 0xBFFF, 0xC000, 0xFEFF, 0xFF00, 0xFFFC, 0xFFFE, 0xFFFF,
        ] {
            let error = destination_error(address).expect("must be refused");
            assert!(error.contains("unicast"), "{address:#06X}: {error}");
        }
    }

    // ---------- boolean flags ----------

    #[test]
    fn boolean_flags_are_case_insensitive_and_trimmed() {
        for value in [
            "1", "true", "TRUE", "True", "yes", "YES", "Yes", "on", "ON", " on ", "\ttrue\n",
        ] {
            assert!(parse_flag_value(value), "{value:?} is on");
        }
        for value in [
            "", " ", "0", "false", "FALSE", "off", "no", "2", "tru", "enabled",
        ] {
            assert!(!parse_flag_value(value), "{value:?} is off");
        }
    }

    #[test]
    fn the_vendor_sweep_is_refused_in_brightness_mode() {
        // The sweep writes 256 frames to the same lamp and would invalidate every
        // readback the brightness-only mode reports as confirmed, so the
        // combination is refused and named instead of being run silently.
        let refused = Flags {
            telink_brightness: true,
            vendor_probe: true,
            ..Flags::default()
        };
        let conflict = refused.conflict().expect("must be refused");
        assert!(conflict.contains("AMARAN_BRIDGE_PROBE_VENDOR"));
        assert!(conflict.contains("AMARAN_BRIDGE_TELINK_BRIGHTNESS"));
        // Every other combination runs; in brightness mode the other channels are
        // ignored rather than merged.
        assert!(Flags {
            vendor_probe: true,
            ..Flags::default()
        }
        .conflict()
        .is_none());
        assert!(Flags {
            telink_brightness: true,
            telink: true,
            lightness: true,
            vendor: true,
            vendor_bind: true,
            ..Flags::default()
        }
        .conflict()
        .is_none());
    }

    #[test]
    fn brightness_mode_demands_the_whitelisted_source_explicitly() {
        // 0x0001 is the address the proxy whitelist forwards the lamp's statuses
        // to; the bridge explains that instead of adopting it silently.
        assert!(brightness_source_error(Some("1")).is_none());
        assert!(brightness_source_error(Some("0x1")).is_none());
        assert!(brightness_source_error(Some(" 01 ")).is_none());
        for required in [
            None,
            Some("0"),
            Some("255"),
            Some("0xFF"),
            Some("0xFFFF"),
            Some("lamp"),
            Some(""),
        ] {
            let error = brightness_source_error(required).expect("must be refused");
            assert!(error.contains("AMARAN_BRIDGE_SRC=1"), "{required:?}: {error}");
        }
        // The refusal gives the reason, not only the value.
        let reason = brightness_source_error(None).expect("must be refused");
        assert!(reason.contains("whitelist"), "{reason}");
    }

    // ---------- reply deadline ----------

    #[test]
    fn a_command_has_no_budget_left_once_its_reply_is_due() {
        let now = Instant::now();
        assert_eq!(operation_budget_at(now, now), None);
        assert_eq!(operation_budget_at(now, now + Duration::from_millis(1)), None);
        // The reserve is not spendable: the reply would miss the tray's timeout.
        assert_eq!(operation_budget_at(now, now + REPLY_RESERVE), None);
        assert_eq!(
            operation_budget_at(now, now + REPLY_RESERVE + Duration::from_millis(1)),
            Some(Duration::from_millis(1))
        );
        // A fresh command gets the whole reply timeout minus the reserve.
        assert_eq!(
            operation_budget_at(now, now + Bridge::REPLY_TIMEOUT),
            Some(Bridge::REPLY_TIMEOUT - REPLY_RESERVE)
        );
    }

    #[test]
    fn attempts_are_capped_by_the_budget_and_never_retried_on_nothing() {
        assert_eq!(status_wait(Duration::from_secs(5)), TELINK_STATUS_WAIT);
        assert_eq!(
            status_wait(Duration::from_millis(120)),
            Duration::from_millis(120)
        );
        assert_eq!(status_wait(Duration::ZERO), Duration::ZERO);
        assert!(retry_allowed(MIN_STATUS_ATTEMPT));
        assert!(!retry_allowed(
            MIN_STATUS_ATTEMPT - Duration::from_millis(1)
        ));
        assert!(!retry_allowed(Duration::ZERO));
        // Two attempts, two writes and the reply still fit the timeout the tray
        // waits for; otherwise a readback could never be reported at all.
        let worst_case = TELINK_STATUS_ATTEMPTS as u32 * TELINK_STATUS_WAIT
            + Duration::from_millis(120)
            + REPLY_RESERVE;
        assert!(worst_case < Bridge::REPLY_TIMEOUT, "{worst_case:?}");
    }

    // ---------- snapshot freshness ----------

    fn readback(seq: u32, at: Instant) -> TelinkReadback {
        TelinkReadback {
            state: mesh::telink::State {
                awake: true,
                mode: mesh::telink::Mode::Cct,
                intensity: 0,
                cct_kelvin: None,
                gm: None,
            },
            seq,
            at,
        }
    }

    /// A `0x26` status frame with the given intensity, packed the way
    /// `mesh::telink::decode_state` documents: awake, CCT, CCT and G/M neutral.
    fn status_frame(intensity: u16) -> Vec<u8> {
        let low64 = u64::from(intensity & 0x03) << 62;
        let high16 = ((intensity >> 2) & 0xFF) | (0x02 << 8);
        let mut packet = [0u8; 10];
        packet[..8].copy_from_slice(&low64.to_le_bytes());
        packet[8..].copy_from_slice(&high16.to_le_bytes());
        packet[1] |= 0x01; // awake
        packet[0] = packet.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        let mut access = vec![mesh::telink::ACCESS_OPCODE];
        access.extend_from_slice(&packet);
        access
    }

    #[test]
    fn the_snapshot_keeps_the_newest_status_and_dedupes_repeats() {
        let state: Arc<Mutex<LampState>> = Arc::new(Mutex::new(LampState::default()));
        let modes = Modes {
            telink: true,
            ..Modes::default()
        };
        note_status(&state, &status_frame(100), 0x20, modes);
        assert_eq!(
            latest_telink(&state).map(|readback| readback.state.intensity),
            Some(100)
        );
        // The proxy retransmits with the same access sequence: not an update.
        note_status(&state, &status_frame(900), 0x20, modes);
        assert_eq!(
            latest_telink(&state).map(|readback| readback.state.intensity),
            Some(100)
        );
        // An older frame delivered again after a reconnect is not an update.
        note_status(&state, &status_frame(700), 0x1F, modes);
        assert_eq!(
            latest_telink(&state).map(|readback| readback.state.intensity),
            Some(100)
        );
        note_status(&state, &status_frame(200), 0x21, modes);
        assert_eq!(
            latest_telink(&state).map(|readback| readback.state.intensity),
            Some(200)
        );
        // Outside the Telink modes nothing is imported at all.
        let idle: Arc<Mutex<LampState>> = Arc::new(Mutex::new(LampState::default()));
        note_status(&idle, &status_frame(300), 0x20, Modes::default());
        assert!(latest_telink(&idle).is_none());
    }

    #[test]
    fn freshness_needs_a_newer_sequence_and_a_later_arrival() {
        let now = Instant::now();
        assert!(telink_is_fresh(&readback(0x0709, now), now, None));
        assert!(telink_is_fresh(&readback(0x0709, now), now, Some(0x0708)));
        assert!(
            !telink_is_fresh(&readback(0x0708, now), now, Some(0x0708)),
            "a repeat does not answer a request"
        );
        assert!(
            !telink_is_fresh(&readback(0x0707, now), now, Some(0x0708)),
            "an older frame does not answer a request"
        );
        assert!(
            !telink_is_fresh(
                &readback(0x0709, now),
                now + Duration::from_millis(1),
                Some(0x0708)
            ),
            "a frame that arrived before the request does not answer it"
        );
        // The sequence comparison itself wraps, so freshness does too.
        assert!(telink_is_fresh(
            &readback(0x0000, now),
            now,
            Some(0x00FF_FFFF)
        ));
    }

    #[test]
    fn a_rejected_status_is_named_in_the_readback_error() {
        let state: Arc<Mutex<LampState>> = Arc::new(Mutex::new(LampState::default()));
        let modes = Modes {
            telink: true,
            ..Modes::default()
        };
        // The mode octet 0x03 breaks the checksum and the mode at once.
        let mut broken = status_frame(500);
        *broken.last_mut().expect("byte") = 0x03;
        note_status(&state, &broken, 0x30, modes);
        let error = telink_timeout_error(&state);
        assert!(error.contains("rejected"), "{error}");
        assert!(
            latest_telink(&state).is_none(),
            "a malformed frame is not a state"
        );
        // A later good frame clears the diagnostic.
        note_status(&state, &status_frame(500), 0x31, modes);
        assert!(!telink_timeout_error(&state).contains("rejected"));
    }

    // ---------- production gate ----------
    //
    // `Flags::modes` is what `main` hands the worker, so these are the flags a
    // running process can act on - the bind and the sweep included, which is
    // exactly what a report-only "ignored" left behind.

    #[test]
    fn brightness_mode_gates_out_the_vendor_bind_and_the_sweep() {
        let requested = Flags {
            telink: true,
            telink_brightness: true,
            lightness: true,
            vendor: true,
            vendor_bind: true,
            vendor_probe: false,
        };
        let modes = requested.modes();
        assert_eq!(
            modes,
            Modes {
                telink_brightness: true,
                ..Modes::default()
            },
            "brightness-only must drop every other mode"
        );
        assert!(!modes.vendor_bind, "no vendor bind in brightness-only");
        assert!(!modes.vendor_probe, "no vendor sweep in brightness-only");
        assert!(!modes.telink && !modes.vendor && !modes.lightness);
        assert!(requested.conflict().is_none(), "this set is accepted");
        // The start-up report comes from the same comparison, so it cannot claim
        // a mode is ignored while the worker still runs it.
        assert_eq!(
            requested.ignored(&modes),
            vec![
                "AMARAN_BRIDGE_TELINK",
                "AMARAN_BRIDGE_LIGHTNESS",
                "AMARAN_BRIDGE_VENDOR",
                "AMARAN_BRIDGE_BIND_VENDOR",
            ]
        );
    }

    #[test]
    fn a_sweep_cannot_reach_the_worker_in_brightness_mode() {
        // The one combination that is refused instead of ignored, and even then
        // the gate drops it: the sweep writes 256 frames and would invalidate
        // every readback around it.
        let requested = Flags {
            telink_brightness: true,
            vendor_probe: true,
            vendor_bind: true,
            ..Flags::default()
        };
        assert!(requested.conflict().is_some(), "refused at start-up");
        let modes = requested.modes();
        assert!(!modes.vendor_probe && !modes.vendor_bind);
        assert_eq!(
            requested.ignored(&modes),
            vec!["AMARAN_BRIDGE_BIND_VENDOR", "AMARAN_BRIDGE_PROBE_VENDOR"]
        );
    }

    #[test]
    fn the_legacy_modes_are_passed_through_unchanged() {
        // The old bind and the sweep keep working where they always ran, so the
        // gate cannot be "off everywhere" by accident.
        let requested = Flags {
            telink: true,
            telink_brightness: false,
            lightness: true,
            vendor: true,
            vendor_bind: true,
            vendor_probe: true,
        };
        let modes = requested.modes();
        assert_eq!(
            modes,
            Modes {
                telink: true,
                telink_brightness: false,
                lightness: true,
                vendor: true,
                vendor_bind: true,
                vendor_probe: true,
            }
        );
        assert!(requested.conflict().is_none());
        assert!(requested.ignored(&modes).is_empty());
        // Nothing requested, nothing run.
        let idle = Flags::default();
        assert_eq!(idle.modes(), Modes::default());
        assert!(idle.ignored(&idle.modes()).is_empty());
    }

    // ---------- write outcome ----------

    #[test]
    fn a_started_write_is_never_reported_as_not_sent() {
        assert_eq!(
            write_outcome(WriteCompletion::Reported(GattCommunicationStatus::Success)),
            WriteOutcome::Sent
        );
        for completion in [
            WriteCompletion::Reported(GattCommunicationStatus::Unreachable),
            WriteCompletion::TimedOut,
            WriteCompletion::Canceled,
            WriteCompletion::Failed("operation failed".to_string()),
        ] {
            match write_outcome(completion) {
                WriteOutcome::InDoubt(reason) => assert!(!reason.is_empty()),
                other => panic!("a started write must stay unknown, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_legacy_write_contract_keeps_its_messages() {
        assert_eq!(WriteOutcome::Sent.into_result(), Ok(()));
        // Both failures still surface, with the text the 5 s paths produced.
        for reason in [
            "write: E_FAIL",
            "write async: operation timed out",
            "write async: operation canceled",
            "write async: operation failed",
            "write rejected: Unreachable",
        ] {
            for outcome in [
                WriteOutcome::NotSent(reason.to_string()),
                WriteOutcome::InDoubt(reason.to_string()),
            ] {
                assert_eq!(outcome.into_result(), Err(reason.to_string()));
            }
        }
    }

    #[test]
    fn an_unknown_brightness_write_sends_the_operator_to_a_fresh_read() {
        // Refused before the stack took the frame: a clean failure, nothing to
        // read afterwards.
        let refused =
            brightness_write_failure(&WriteOutcome::NotSent("write: E_FAIL".to_string()))
                .expect("a refused call is a failure");
        assert!(refused.contains("not applied"), "{refused}");
        assert!(!refused.contains("may have reached"), "{refused}");
        assert!(!refused.contains("get_intensity"), "{refused}");

        // The stack took the frame and its fate is unknown: never "not applied",
        // never a repeat, always a read.
        for reason in [
            "write async: operation timed out",
            "write async: operation canceled",
            "write rejected: Unreachable",
        ] {
            let unknown = brightness_write_failure(&WriteOutcome::InDoubt(reason.to_string()))
                .expect("an unconfirmed write is a failure");
            assert!(unknown.contains("unknown"), "{unknown}");
            assert!(unknown.contains("may have reached the lamp"), "{unknown}");
            assert!(unknown.contains("get_intensity"), "{unknown}");
            assert!(unknown.contains("instead of repeating the set"), "{unknown}");
            assert!(!unknown.contains("not applied"), "{unknown}");
            assert!(unknown.contains(reason), "{unknown}");
        }

        assert_eq!(brightness_write_failure(&WriteOutcome::Sent), None);
    }

    #[test]
    fn a_status_request_is_never_called_unsent_when_its_fate_is_unknown() {
        let refused = status_request_failure(&WriteOutcome::NotSent("write: E_FAIL".to_string()))
            .expect("a refused call is a failure");
        assert!(refused.contains("not sent"), "{refused}");

        let unknown = status_request_failure(&WriteOutcome::InDoubt(
            "write async: operation timed out".to_string(),
        ))
        .expect("an unconfirmed request is a failure");
        assert!(unknown.contains("unknown"), "{unknown}");
        assert!(!unknown.contains("not sent"), "{unknown}");

        assert_eq!(status_request_failure(&WriteOutcome::Sent), None);
    }
}
