//! USB-assisted BLE setup. One LED worker drives every remembered nearby lamp.
use crate::config::{self, read_config_strict as read_setup_config, Config, LedTransport};

const SERVICE_UUID: &str = "7d2ea28a-f7bd-485a-bd9d-92ad6ecfe93e";

/// USB flashing and pairing must agree on what identifies a BroGlow lamp.
pub(crate) fn usb_pair_identity(line: &str) -> anyhow::Result<&str> {
    let identity = line
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("broglow_pair identity=")
        .and_then(|s| s.strip_suffix(SERVICE_UUID))
        .and_then(|s| s.strip_suffix(" service="))
        .ok_or_else(|| anyhow::anyhow!("USB reply is not the expected BroGlow pairing protocol"))?;
    anyhow::ensure!(
        identity.len() == 12
            && identity
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "USB reply has an invalid six-byte lamp identity"
    );
    Ok(identity)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupMode {
    Manual,
    Automatic,
    UsbReplug,
}

#[derive(clap::Subcommand)]
pub enum BleCommand {
    /// Discover lamps for 8 seconds (disable the lamp first).
    Scan,
    /// Remember a lamp via its USB cable, then pair it over Bluetooth (macOS).
    Pair {
        /// Explicit USB serial path; otherwise require exactly one ESP32 303a:1001.
        #[arg(long)]
        port: Option<String>,
        /// Add a new USB lamp without overriding saved preferences.
        #[arg(long, hide = true)]
        automatic: bool,
        /// The watcher observed this attachment after its initial USB snapshot.
        #[arg(long, hide = true, requires = "automatic")]
        usb_replug: bool,
    },
    /// Add a remembered CoreBluetooth ID and enable all saved BLE lamps.
    Add { id: String },
    /// Forget a saved lamp (does not erase its Bluetooth bond).
    Remove { id: String },
    /// Name a remembered lamp; an empty name restores its automatic label.
    Rename { id: String, name: String },
    /// Save brightness (0–100); without --id, apply to all lamps and clear overrides.
    Brightness {
        percent: u8,
        /// A remembered CoreBluetooth ID; omit to set all lamps.
        #[arg(long)]
        id: Option<String>,
    },
    /// List remembered lamps and their current connection states.
    List,
    /// Return to USB (disabled until explicitly enabled).
    Usb,
    /// Enable the selected lamp transport.
    On,
    /// Disable either transport, retaining all remembered lamps.
    Off,
    /// Show the actual background worker's recent status.
    Status,
}

pub fn command(command: BleCommand) -> anyhow::Result<()> {
    if matches!(command, BleCommand::Status) {
        let status = crate::led::connection_status();
        println!("{}: {}", status.state, status.detail);
        for device in status.devices {
            println!("{}  {}: {}", device.id, device.state, device.detail);
        }
        return Ok(());
    }
    match command {
        BleCommand::Scan => return scan(&read_setup_config()?),
        BleCommand::Pair {
            port,
            automatic,
            usb_replug,
        } => {
            let mode = if usb_replug {
                SetupMode::UsbReplug
            } else if automatic {
                SetupMode::Automatic
            } else {
                SetupMode::Manual
            };
            return pair(port, mode);
        }
        BleCommand::List => {
            let cfg = read_setup_config()?;
            let status = crate::led::connection_status();
            for id in cfg.ble_ids() {
                if let Some(device) = status.devices.iter().find(|d| d.id == id) {
                    println!("{id}  {}: {}", device.state, device.detail);
                } else {
                    println!("{id}  {}: {}", status.state, status.detail);
                }
            }
            return Ok(());
        }
        _ => {}
    }
    config::update_config(|cfg| {
        match command {
            BleCommand::Add { id } => {
                #[cfg(target_os = "macos")]
                {
                    let id = uuid::Uuid::parse_str(&id)?.to_string();
                    remember(cfg, id);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = id;
                    anyhow::bail!("BLE control is supported on macOS only");
                }
            }
            BleCommand::Remove { id } => {
                #[cfg(target_os = "macos")]
                let id = uuid::Uuid::parse_str(&id)?.to_string();
                anyhow::ensure!(
                    cfg.ble_ids().contains(&id),
                    "This lamp is not remembered: {id}"
                );
                cfg.ble_peripherals = cfg
                    .ble_ids()
                    .into_iter()
                    .filter(|saved| saved != &id)
                    .collect();
                cfg.lamp_names.remove(&id);
                cfg.lamp_brightness.remove(&id);
                if cfg.ble_peripherals.is_empty() && cfg.led_transport == LedTransport::Ble {
                    cfg.led_enabled = false;
                }
            }
            BleCommand::Rename { id, name } => {
                #[cfg(target_os = "macos")]
                let id = uuid::Uuid::parse_str(&id)?.to_string();
                anyhow::ensure!(
                    cfg.ble_ids().contains(&id),
                    "This lamp is not remembered: {id}"
                );
                let name = name.trim();
                anyhow::ensure!(
                    name.chars().count() <= 40 && !name.chars().any(char::is_control),
                    "Use a lamp name of at most 40 characters without control characters"
                );
                if name.is_empty() {
                    cfg.lamp_names.remove(&id);
                } else {
                    cfg.lamp_names.insert(id, name.to_owned());
                }
            }
            BleCommand::Brightness { percent, id } => {
                anyhow::ensure!(percent <= 100, "Brightness must be between 0 and 100");
                if let Some(id) = id {
                    #[cfg(target_os = "macos")]
                    let id = uuid::Uuid::parse_str(&id)?.to_string();
                    anyhow::ensure!(
                        cfg.ble_ids().contains(&id),
                        "This lamp is not remembered: {id}"
                    );
                    cfg.lamp_brightness.insert(id, percent);
                } else {
                    cfg.led_brightness = percent;
                    cfg.lamp_brightness.clear();
                }
            }
            BleCommand::Usb => {
                cfg.led_transport = LedTransport::Usb;
                cfg.led_enabled = false;
            }
            BleCommand::On => {
                anyhow::ensure!(
                    cfg.led_transport != LedTransport::Ble || !cfg.ble_ids().is_empty(),
                    "Add a Bluetooth lamp before enabling BLE control"
                );
                cfg.led_enabled = true;
            }
            BleCommand::Off => cfg.led_enabled = false,
            BleCommand::Status | BleCommand::List | BleCommand::Scan | BleCommand::Pair { .. } => {
                unreachable!()
            }
        }
        Ok(())
    })?;
    println!("Saved lamp settings.");
    Ok(())
}

/// Use the installed identity and keep setup/rollback alive if the tray quits.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn pair_from_app(mode: SetupMode) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        let log = config::config_file_path()
            .with_file_name(format!("pairing-{}.log", std::process::id()));
        std::fs::create_dir_all(log.parent().unwrap())?;
        // A file, not a pipe: closing the tray must not break the child's rollback.
        let mut command = std::process::Command::new(crate::mac_bundle_executable()?);
        command.args(["ble", "pair"]);
        if mode != SetupMode::Manual {
            command.arg("--automatic");
        }
        if mode == SetupMode::UsbReplug {
            command.arg("--usb-replug");
        }
        let result = command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log)?)
            .status();
        let error = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(log);
        let status = result?;
        anyhow::ensure!(
            status.success(),
            "USB setup failed ({status}): {}",
            error.trim()
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = mode;
        anyhow::bail!("Bluetooth setup is supported on macOS only")
    }
}

#[cfg(target_os = "macos")]
fn remember(cfg: &mut Config, id: String) {
    cfg.ble_peripherals = cfg.ble_ids();
    cfg.ble_peripherals.push(id);
    cfg.ble_peripherals.sort();
    cfg.ble_peripherals.dedup();
    cfg.led_transport = LedTransport::Ble;
    cfg.led_enabled = true;
}

#[cfg(not(target_os = "macos"))]
fn scan(_: &Config) -> anyhow::Result<()> {
    anyhow::bail!("BLE control is supported on macOS only")
}
#[cfg(not(target_os = "macos"))]
fn pair(_: Option<String>, _: SetupMode) -> anyhow::Result<()> {
    anyhow::bail!("BLE pairing is supported on macOS only")
}
#[cfg(not(target_os = "macos"))]
pub fn run(_: &Config) -> anyhow::Result<()> {
    anyhow::bail!("BLE control is supported on macOS only")
}
#[cfg(target_os = "macos")]
pub(crate) use mac::{
    identify_lamp, preview_brightness, preview_lamp_brightness, run, UsbAutoPair,
};
#[cfg(target_os = "windows")]
pub(crate) fn identify_lamp(_: &str) -> anyhow::Result<()> {
    anyhow::bail!("Bluetooth lamp identification is supported on macOS only")
}
#[cfg(target_os = "windows")]
pub(crate) fn preview_brightness(_: u8) {}
#[cfg(target_os = "windows")]
pub(crate) fn preview_lamp_brightness(_: &str, _: u8) -> anyhow::Result<()> {
    anyhow::bail!("Bluetooth lamp brightness preview is supported on macOS only")
}
#[cfg(target_os = "macos")]
use mac::{pair, scan};

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use anyhow::{bail, Context, Result};
    use btleplug::api::{
        Central, CentralEvent, CentralState, CharPropFlags, Characteristic, Manager as _,
        Peripheral as _, RetrievePeripheralsOptions, ScanFilter, Service, WriteType,
    };
    use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
    use futures_util::{future::LocalBoxFuture, stream::FuturesUnordered, FutureExt, StreamExt};
    use std::cell::{Cell, RefCell};
    use std::{
        collections::BTreeMap,
        future::Future,
        sync::{Mutex, OnceLock},
        time::{Duration, Instant as StdInstant},
    };
    use tokio::sync::{broadcast, Notify};
    use tokio::time::{sleep, timeout, Instant};
    use uuid::Uuid;

    const SERVICE: Uuid = match Uuid::try_parse(SERVICE_UUID) {
        Ok(service) => service,
        Err(_) => panic!("Invalid BroGlow service UUID"),
    };
    const STATUS: Uuid = Uuid::from_u128(0x7d2ea28b_f7bd_485a_bd9d_92ad6ecfe93e);
    const BRIGHTNESS: Uuid = Uuid::from_u128(0x7d2ea28c_f7bd_485a_bd9d_92ad6ecfe93e);
    const NAME: Uuid = Uuid::from_u128(0x7d2ea28d_f7bd_485a_bd9d_92ad6ecfe93e);
    /// Read-only firmware version string (firmware 1.2.0 and later).
    const VERSION: Uuid = Uuid::from_u128(0x7d2ea28e_f7bd_485a_bd9d_92ad6ecfe93e);
    const SCHEMA: Uuid = Uuid::from_u128(0x7d2ea28f_f7bd_485a_bd9d_92ad6ecfe93e);
    const GATT_SCHEMA: u8 = 1;
    const POLL: Duration = Duration::from_millis(250);
    const HEARTBEAT: Duration = Duration::from_secs(2);
    const OP_TIMEOUT: Duration = Duration::from_secs(10);
    const PREVIEW_DURATION: Duration = Duration::from_secs(2);
    const IDENTIFY_DURATION: Duration = Duration::from_millis(900);
    static PREVIEW: Mutex<BTreeMap<Option<Uuid>, BrightnessPreview>> = Mutex::new(BTreeMap::new());
    static PREVIEW_CHANGED: Notify = Notify::const_new();

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct BrightnessPreview {
        percent: u8,
        identify: bool,
        requested_at: StdInstant,
    }

    impl BrightnessPreview {
        fn active_at(self, now: StdInstant) -> bool {
            // Expire queued requests before reconnect; firmware owns the full effect.
            now.saturating_duration_since(self.requested_at) < PREVIEW_DURATION
        }

        fn duration(self) -> Duration {
            if self.identify {
                IDENTIFY_DURATION
            } else {
                PREVIEW_DURATION
            }
        }

        fn payload(self) -> [u8; 2] {
            [self.percent, if self.identify { 2 } else { 1 }]
        }
    }

    /// A process-local preview never changes preferences or enables the lamp.
    pub(crate) fn preview_brightness(percent: u8) {
        if percent > 100 {
            return;
        }
        store_preview(None, percent, false);
    }

    pub(crate) fn preview_lamp_brightness(id: &str, percent: u8) -> Result<()> {
        request_lamp_preview(id, percent, false)
    }

    pub(crate) fn identify_lamp(id: &str) -> Result<()> {
        request_lamp_preview(id, 100, true)
    }

    fn request_lamp_preview(id: &str, percent: u8, identify: bool) -> Result<()> {
        let target = Uuid::parse_str(id)?;
        let id = target.to_string();
        anyhow::ensure!(percent <= 100, "Brightness must be between 0 and 100");
        let cfg = read_setup_config()?;
        anyhow::ensure!(
            cfg.ble_ids().contains(&id),
            "This lamp is not remembered: {id}"
        );
        anyhow::ensure!(
            cfg.led_enabled && cfg.led_transport == LedTransport::Ble,
            "Enable Bluetooth lamps before previewing brightness"
        );
        anyhow::ensure!(
            crate::led::connection_status()
                .devices
                .iter()
                .any(|device| device.id == id && device.state == "connected"),
            "This lamp is not connected; wait for it to reconnect"
        );
        store_preview(Some(target), percent, identify);
        Ok(())
    }

    fn store_preview(target: Option<Uuid>, percent: u8, identify: bool) {
        let now = StdInstant::now();
        let mut previews = PREVIEW.lock().unwrap_or_else(|error| error.into_inner());
        previews.retain(|_, preview| preview.active_at(now));
        previews.insert(
            target,
            BrightnessPreview {
                percent,
                identify,
                requested_at: now,
            },
        );
        drop(previews);
        PREVIEW_CHANGED.notify_waiters();
    }

    fn current_preview(id: Uuid) -> Option<BrightnessPreview> {
        let now = StdInstant::now();
        let previews = PREVIEW.lock().unwrap_or_else(|error| error.into_inner());
        previews
            .get(&None)
            .into_iter()
            .chain(previews.get(&Some(id)))
            .copied()
            .filter(|preview| preview.active_at(now))
            .max_by_key(|preview| preview.requested_at)
    }

    fn pending_preview(
        last: Option<BrightnessPreview>,
        current: Option<BrightnessPreview>,
        now: StdInstant,
    ) -> Option<BrightnessPreview> {
        current.filter(|preview| {
            last.is_none_or(|last| preview.requested_at > last.requested_at)
                && preview.active_at(now)
        })
    }

    fn radio_lock() -> Result<std::fs::File> {
        anyhow::ensure!(
            std::env::current_exe()? == crate::mac_bundle_executable()?,
            "Run broglow install; Bluetooth requires the installed BroGlow.app identity"
        );
        let path = config::config_file_path().with_file_name(".ble.lock");
        std::fs::create_dir_all(path.parent().unwrap())?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        file.try_lock().map_err(|e| {
            anyhow::anyhow!("Bluetooth is busy; disable the lamp and wait before scanning: {e}")
        })?;
        Ok(file)
    }

    /// One runtime for the life of the process; the adapter's event task is
    /// spawned on the runtime that created it and dies with it.
    fn runtime() -> &'static tokio::runtime::Runtime {
        static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("Tokio runtime")
        })
    }

    // Every radio wait is both bounded and interruptible, including discovery/connect.
    async fn wait<T>(
        future: impl Future<Output = Result<T>>,
        keep: &impl Fn() -> bool,
    ) -> Result<T> {
        wait_for(future, keep, OP_TIMEOUT).await
    }

    async fn wait_for<T>(
        future: impl Future<Output = Result<T>>,
        keep: &impl Fn() -> bool,
        limit: Duration,
    ) -> Result<T> {
        tokio::pin!(future);
        let deadline = sleep(limit);
        tokio::pin!(deadline);
        loop {
            if !keep() {
                bail!("Lamp settings changed");
            }
            tokio::select! {
                result = &mut future => return result,
                _ = &mut deadline => bail!("Bluetooth timed out; check power and Privacy & Security > Bluetooth > BroGlow"),
                _ = sleep(POLL) => {},
            }
        }
    }

    /// One adapter for the life of the process. btleplug's CoreBluetooth
    /// thread never exits, so an adapter per run leaked a CBCentralManager,
    /// and a connect pending in a leaked central completed later as a link no
    /// task could see or cancel. `radio_lock` keeps the worker, `scan` and
    /// `pair` from using it at the same time.
    async fn adapter(keep: &impl Fn() -> bool) -> Result<Adapter> {
        static ADAPTER: Mutex<Option<Adapter>> = Mutex::new(None);
        if let Some(adapter) = ADAPTER.lock().unwrap().clone() {
            return Ok(adapter);
        }
        let adapter = wait(
            async {
                let manager = Manager::new().await?;
                manager
                    .adapters()
                    .await?
                    .into_iter()
                    .next()
                    .context("No Bluetooth adapter; check Bluetooth permission for BroGlow")
            },
            keep,
        )
        .await?;
        *ADAPTER.lock().unwrap() = Some(adapter.clone());
        Ok(adapter)
    }

    async fn start(adapter: &Adapter, keep: &impl Fn() -> bool) -> Result<()> {
        wait(
            async {
                match adapter.adapter_state().await? {
                    CentralState::PoweredOn => {}
                    CentralState::PoweredOff => {
                        bail!("Bluetooth is off; turn it on in System Settings")
                    }
                    _ => bail!(
                        "Bluetooth unavailable; allow BroGlow in Privacy & Security > Bluetooth"
                    ),
                }
                adapter
                    .start_scan(ScanFilter {
                        services: vec![SERVICE],
                    })
                    .await?;
                Ok(())
            },
            keep,
        )
        .await
    }

    pub(super) fn scan(cfg: &Config) -> Result<()> {
        anyhow::ensure!(
            !cfg.led_enabled,
            "Run broglow ble off, wait 3 seconds, then scan"
        );
        let _lock = radio_lock()?;
        runtime().block_on(async {
            let keep = || !config::read_config().led_enabled;
            let adapter = adapter(&keep).await?;
            let result = async {
                start(&adapter, &keep).await?;
                wait(
                    async {
                        sleep(Duration::from_secs(8)).await;
                        Ok(())
                    },
                    &keep,
                )
                .await?;
                let mut found = 0;
                for p in adapter.peripherals().await? {
                    if let Some(props) = p.properties().await? {
                        if props.services.contains(&SERVICE) {
                            println!("{}  {}", p.id(), props.local_name.unwrap_or_default());
                            found += 1;
                        }
                    }
                }
                println!("Found {found} lamp(s). Add one with `broglow ble add <ID>`.");
                Ok(())
            }
            .await;
            let _ = timeout(Duration::from_secs(1), adapter.stop_scan()).await;
            result
        })
    }

    /// Only probe a unique native ESP32 USB candidate; INFO proves firmware identity.
    fn pair_port(
        override_path: Option<String>,
        ports: &[serialport::SerialPortInfo],
    ) -> Result<String> {
        if let Some(path) = override_path {
            return Ok(path);
        }
        let mut candidates: Vec<_> = ports
            .iter()
            .filter(|p| {
                matches!(&p.port_type, serialport::SerialPortType::UsbPort(usb)
                if usb.vid == 0x303a && usb.pid == 0x1001)
            })
            .map(|p| p.port_name.clone())
            .collect();
        let twins = candidates.clone();
        candidates.retain(|path| {
            !path.starts_with("/dev/tty.")
                || !twins.contains(&path.replacen("/dev/tty.", "/dev/cu.", 1))
        });
        candidates.sort();
        candidates.dedup();
        anyhow::ensure!(candidates.len() == 1,
            "Expected one ESP32 USB candidate (303a:1001), found {}. Attach the lamp's data cable or use --port with its verified serial path", candidates.len());
        Ok(candidates.remove(0))
    }

    #[derive(Default)]
    pub(crate) struct UsbAutoPair {
        attempted: std::collections::BTreeSet<String>,
        attached: Option<std::collections::BTreeSet<String>>,
    }

    impl UsbAutoPair {
        pub(crate) fn poll(&mut self) -> Option<SetupMode> {
            let (Ok(ports), Ok(cfg)) = (serialport::available_ports(), read_setup_config()) else {
                return None; // An enumeration error is not an unplug event.
            };
            self.observe(&ports, &cfg)
        }

        fn observe(
            &mut self,
            ports: &[serialport::SerialPortInfo],
            cfg: &Config,
        ) -> Option<SetupMode> {
            let attachment = |port: &serialport::SerialPortInfo| {
                // macOS exposes tty/cu twins for one physical attachment.
                let path = port.port_name.replacen("/dev/tty.", "/dev/cu.", 1);
                format!("{path}:{:?}", port.port_type)
            };
            let attached: std::collections::BTreeSet<_> = ports.iter().map(attachment).collect();
            self.attempted.retain(|key| attached.contains(key));
            let previous = self.attached.replace(attached);
            let Ok(path) = pair_port(None, ports) else {
                return None; // Require one unambiguous native USB candidate.
            };
            let port = ports.iter().find(|port| port.port_name == path).unwrap();
            if !self.attempted.insert(attachment(port)) {
                return None;
            }
            let mode = if previous.is_some_and(|ports| !ports.contains(&attachment(port))) {
                SetupMode::UsbReplug
            } else {
                SetupMode::Automatic
            };
            if let serialport::SerialPortType::UsbPort(usb) = &port.port_type {
                if let Some(serial) = &usb.serial_number {
                    let identity = serial.replace(':', "").to_ascii_lowercase();
                    if already_set_up(mode, cfg, &identity) {
                        return None;
                    }
                }
            }
            Some(mode) // INFO, never the USB descriptor, authorizes PAIR.
        }
    }

    /// `paused`: setup disabled lamp control itself, rather than the running
    /// worker finding the lamp. Any other change to the selection wins over
    /// automatic setup.
    fn remember_usb(
        latest: &mut Config,
        original: &Config,
        paused: bool,
        identity: String,
        id: String,
        mode: SetupMode,
    ) -> Result<()> {
        if mode != SetupMode::Manual {
            anyhow::ensure!(
                latest.led_enabled == (original.led_enabled && !paused)
                    && latest.led_transport == original.led_transport
                    && latest.led_port == original.led_port
                    && latest.ble_ids() == original.ble_ids(),
                "Lamp selection changed during automatic setup; retry Add lamp"
            );
            anyhow::ensure!(
                !already_set_up(mode, latest, &identity),
                "USB lamp preference changed during automatic setup; retry Add lamp"
            );
        }
        latest.usb_lamps.insert(identity, id.clone());
        if mode != SetupMode::Manual && latest.ble_ids().contains(&id) {
            // A lamp added before USB tracking existed keeps its chosen transport
            // and enabled state; discovering its USB identity is not an opt-in.
            latest.led_enabled = original.led_enabled;
        } else {
            remember(latest, id);
        }
        Ok(())
    }

    fn parse_pair_identity(line: &str) -> Result<[u8; 6]> {
        let identity = usb_pair_identity(line)?;
        let mut bytes = [0; 6];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&identity[i * 2..i * 2 + 2], 16)?;
        }
        Ok(bytes)
    }

    fn usb_identity(port: &mut dyn serialport::SerialPort, command: &[u8]) -> Result<[u8; 6]> {
        port.write_all(command)?;
        port.flush()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut line = Vec::new();
        while std::time::Instant::now() < deadline {
            let mut byte = [0];
            match port.read(&mut byte) {
                Ok(1) if byte[0] == b'\n' => {
                    if line.starts_with(b"broglow_pair") {
                        return parse_pair_identity(std::str::from_utf8(&line)?);
                    }
                    line.clear(); // Ignore ordinary firmware diagnostic lines.
                }
                Ok(1) => {
                    anyhow::ensure!(line.len() < 256, "Unexpected oversized USB reply");
                    line.push(byte[0]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => return Err(e.into()),
                Ok(0) => bail!("USB serial connection closed before the firmware reply"),
                _ => {}
            }
        }
        bail!("No BroGlow INFO/PAIR reply over USB; close serial monitors and flash the current C3 firmware")
    }

    /// The whole `0xffff` manufacturer data of a BroGlow service advertisement.
    fn advertised_identity(props: &btleplug::api::PeripheralProperties) -> Option<&[u8]> {
        props
            .services
            .contains(&SERVICE)
            .then(|| props.manufacturer_data.get(&0xffff))
            .flatten()
            .map(Vec::as_slice)
    }

    fn identity_matches(props: &btleplug::api::PeripheralProperties, identity: &[u8; 6]) -> bool {
        advertised_identity(props) == Some(identity.as_slice())
    }

    /// Only USB mirroring holds the lamp's serial port; then INFO must wait
    /// until the paused worker releases it.
    fn info_before_pause(cfg: &Config) -> bool {
        !(cfg.led_enabled && cfg.led_transport == LedTransport::Usb)
    }

    fn open_usb(path: &str) -> Result<(Box<dyn serialport::SerialPort>, [u8; 6])> {
        let mut serial = serialport::new(path, 115_200)
            .timeout(Duration::from_millis(100))
            .open()
            .with_context(|| format!("Opening USB lamp at {path}; close other serial monitors"))?;
        serial.write_data_terminal_ready(true)?;
        serial.clear(serialport::ClearBuffer::Input)?;
        let identity = usb_identity(serial.as_mut(), b"INFO\n")?;
        Ok((serial, identity))
    }

    fn usb_key(identity: &[u8; 6]) -> String {
        identity.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Only a detected replug can re-add a forgotten board, when opted in.
    fn already_set_up(mode: SetupMode, cfg: &Config, identity: &str) -> bool {
        mode != SetupMode::Manual
            && cfg.usb_lamps.get(identity).is_some_and(|id| {
                mode != SetupMode::UsbReplug
                    || !cfg.auto_add_forgotten_usb
                    || cfg.ble_ids().contains(id)
            })
    }

    const SETUP_SCAN: Duration = Duration::from_secs(8);
    /// The worker writes sightings every second while asked; silence means it
    /// is not scanning.
    const WORKER_REPLY: Duration = Duration::from_secs(3);

    /// A running BLE worker can look for the lamp, unless the lamp is connected
    /// to this Mac: a connected lamp stops advertising until it disconnects.
    fn worker_can_find(
        cfg: &Config,
        identity: &[u8; 6],
        status: &crate::led::ConnectionStatus,
    ) -> bool {
        let connected = cfg.usb_lamps.get(&usb_key(identity)).is_some_and(|id| {
            status.devices.iter().any(|device| {
                &device.id == id && matches!(device.state.as_str(), "connected" | "connecting")
            })
        });
        cfg.led_enabled
            && cfg.led_transport == LedTransport::Ble
            && !cfg.ble_ids().is_empty()
            && !connected
    }

    /// Distinct lamps that advertised exactly this identity at or after `since`.
    fn fresh_matches(sightings: &Sightings, identity: &[u8; 6], since: u64) -> Vec<String> {
        sightings
            .lamps
            .iter()
            .filter(|(_, (seen, at))| seen.as_slice() == identity && *at >= since)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Opens the pairing window while the running worker watches for the lamp.
    /// `None`: no scanning worker answered, or it did not see the lamp.
    fn find_with_worker(
        serial: &mut dyn serialport::SerialPort,
        identity: &[u8; 6],
    ) -> Result<Option<String>> {
        let request = setup_request_path();
        std::fs::write(&request, now_ms().to_string())?;
        let found = (|| {
            anyhow::ensure!(
                usb_identity(serial, b"PAIR\n")? == *identity,
                "USB lamp identity changed between INFO and PAIR; selection was not saved"
            );
            let sent = now_ms();
            let started = StdInstant::now();
            loop {
                std::thread::sleep(POLL);
                let sightings: Sightings = std::fs::read(sightings_path())
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or_default();
                if sightings.updated_ms < sent && started.elapsed() >= WORKER_REPLY {
                    return Ok(None);
                }
                if started.elapsed() >= SETUP_SCAN {
                    let mut matching = fresh_matches(&sightings, identity, sent);
                    anyhow::ensure!(matching.len() <= 1,
                        "Expected exactly one BLE advertisement matching the USB lamp, found {}; check Bluetooth and current firmware", matching.len());
                    return Ok(matching.pop());
                }
            }
        })();
        let _ = std::fs::remove_file(request);
        found
    }

    pub(super) fn pair(port_override: Option<String>, mode: SetupMode) -> Result<()> {
        let ports = if port_override.is_some() {
            Vec::new()
        } else {
            serialport::available_ports()?
        };
        let path = pair_port(port_override, &ports)?;
        let lock_path = config::config_file_path().with_file_name(".pair.lock");
        std::fs::create_dir_all(lock_path.parent().unwrap())?;
        let _setup = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        _setup.try_lock().map_err(|e| {
            anyhow::anyhow!("Lamp setup is already running; wait for it to finish: {e}")
        })?;
        // BLE mirroring never touches the cable, so INFO runs before the pause:
        // replugging a known lamp then leaves every connected lamp alone.
        let current = read_setup_config()?;
        let mut usb = if info_before_pause(&current) {
            let (serial, identity) = open_usb(&path)?;
            if already_set_up(mode, &current, &usb_key(&identity)) {
                return Ok(());
            }
            Some((serial, identity))
        } else {
            None
        };
        // A running BLE worker looks for the new lamp itself, so the connected
        // lamps stay connected; it then starts the new lamp's own task.
        if let Some((serial, identity)) = &mut usb {
            if worker_can_find(&current, identity, &crate::led::connection_status()) {
                println!("Verified BroGlow firmware on {path}; opening its pairing window.");
                if let Some(id) = find_with_worker(serial.as_mut(), identity)? {
                    config::update_config(|latest| {
                        remember_usb(latest, &current, false, usb_key(identity), id.clone(), mode)
                    })?;
                    println!("Remembered lamp {id}. The tray service is connecting; approve any macOS pairing request for this lamp.");
                    return Ok(());
                }
                println!("The lamp worker did not see this lamp; pausing lamp control to scan.");
            }
        }
        let (original_bytes, original, paused) = {
            let _config_lock = config::acquire_config_lock()?;
            let original_bytes = match std::fs::read(config::config_file_path()) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            let original: Config = original_bytes
                .as_deref()
                .map(serde_json::from_slice)
                .transpose()?
                .unwrap_or_default();
            let mut paused = original.clone();
            paused.led_enabled = false;
            config::write_config(&paused)?;
            (original_bytes, original, paused)
        };
        let result = (|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            let _worker = loop {
                match crate::led::worker_lease() {
                    Ok(lease) => break lease,
                    Err(_) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(100))
                    }
                    Err(error) => return Err(error),
                }
            };
            let _radio = radio_lock()?;
            let (mut serial, identity) = match usb {
                Some(usb) => usb,
                None => open_usb(&path)?,
            };
            if already_set_up(mode, &original, &usb_key(&identity)) {
                return Ok(false);
            }
            println!("Verified BroGlow firmware on {path}; opening its pairing window.");
            anyhow::ensure!(
                usb_identity(serial.as_mut(), b"PAIR\n")? == identity,
                "USB lamp identity changed between INFO and PAIR; selection was not saved"
            );
            drop(serial);
            let id = runtime().block_on(async {
                let keep = || !config::read_config().led_enabled;
                let adapter = adapter(&keep).await?;
                let found = async {
                    start(&adapter, &keep).await?;
                    wait(async { sleep(SETUP_SCAN).await; Ok(()) }, &keep).await?;
                    let mut matching = Vec::new();
                    for p in adapter.peripherals().await? {
                        if p.properties().await?.is_some_and(|props| identity_matches(&props, &identity)) {
                            matching.push(p.id().to_string());
                        }
                    }
                    anyhow::ensure!(matching.len() == 1,
                        "Expected exactly one BLE advertisement matching the USB lamp, found {}; check Bluetooth and current firmware", matching.len());
                    Ok(matching.remove(0))
                }.await;
                let _ = timeout(Duration::from_secs(1), adapter.stop_scan()).await;
                found
            })?;
            config::update_config(|latest| {
                remember_usb(
                    latest,
                    &original,
                    true,
                    usb_key(&identity),
                    id.clone(),
                    mode,
                )
            })?;
            println!("Remembered lamp {id}. The tray service will connect automatically; approve any macOS pairing request for this lamp.");
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            let _config_lock = config::acquire_config_lock()?;
            let mut latest = read_setup_config()
                .context("Pairing failed; cannot safely restore unreadable settings")?;
            if serde_json::to_value(&latest)? == serde_json::to_value(&paused)? {
                if let Some(bytes) = original_bytes {
                    let path = config::config_file_path();
                    let tmp = path.with_extension(format!("{}.restore.tmp", std::process::id()));
                    std::fs::write(&tmp, bytes)?;
                    std::fs::rename(tmp, path)?;
                } else {
                    std::fs::remove_file(config::config_file_path())?;
                }
            } else if !latest.led_enabled {
                latest.led_enabled = original.led_enabled;
                config::write_config(&latest)
                    .context("Pairing failed; could not restore previous lamp enable setting")?;
            }
        }
        result.map(|_| ())
    }

    pub(crate) fn run(cfg: &Config) -> Result<()> {
        let ids = cfg.ble_ids();
        anyhow::ensure!(
            !ids.is_empty(),
            "Add lamps: broglow ble off; broglow ble scan; broglow ble add <ID>"
        );
        let _lock = radio_lock()?;
        runtime().block_on(async {
            let keep_config = RefCell::new((StdInstant::now(), cfg.clone()));
            let keep = || {
                let mut cached = keep_config.borrow_mut();
                if cached.0.elapsed() >= POLL {
                    *cached = (StdInstant::now(), config::read_config());
                }
                // With no lamp left to drive, stop scanning instead of idling.
                crate::led::same_target(cfg, &cached.1) && !cached.1.ble_ids().is_empty()
            };
            crate::led::publish_status(cfg, "searching", "Initializing Bluetooth");
            let adapter = adapter(&keep).await?;
            // The saved lamps this worker drives now, re-read while it runs.
            let targets = RefCell::new(Vec::<String>::new());
            let statuses = RefCell::new(Vec::<crate::led::DeviceStatus>::new());
            let update = |id: &str, state: &str, detail: &str| {
                let mut devices = statuses.borrow_mut();
                // A forgotten lamp's last words must not bring its row back.
                if let Some(device) = devices.iter_mut().find(|d| d.id == id) {
                    let firmware = device.firmware.take();
                    *device = crate::led::DeviceStatus::new(id, state, detail);
                    device.firmware = firmware;
                    crate::led::publish_ble_status(cfg, devices.clone());
                }
            };
            // Read once per connection; the popover offers a USB update from it.
            let record_firmware = |id: &str, version: Option<String>| {
                let mut devices = statuses.borrow_mut();
                if let Some(device) = devices.iter_mut().find(|d| d.id == id) {
                    device.firmware = version;
                    crate::led::publish_ble_status(cfg, devices.clone());
                }
            };
            let refresh = || {
                let ids = config::read_config().ble_ids();
                if *targets.borrow() != ids {
                    let mut devices = statuses.borrow_mut();
                    let previous = std::mem::take(&mut *devices);
                    *devices = ids
                        .iter()
                        .map(|id| {
                            previous
                                .iter()
                                .find(|d| &d.id == id)
                                .cloned()
                                .unwrap_or_else(|| {
                                    crate::led::DeviceStatus::new(
                                        id,
                                        "searching",
                                        "Waiting for a fresh advertisement",
                                    )
                                })
                        })
                        .collect();
                    crate::led::publish_ble_status(cfg, devices.clone());
                }
                ids
            };
            let (advertisements, _) = broadcast::channel(ids.len().max(8) * 2);
            let scan_error = RefCell::new(None);
            // All futures share one adapter/runtime. A missing lamp or a pairing
            // prompt cannot delay another lamp's writes or heartbeat.
            let (adapter, keep, targets, advertisements, scan_error, update, record_firmware) = (
                &adapter,
                &keep,
                &targets,
                &advertisements,
                &scan_error,
                &update,
                &record_firmware,
            );
            tokio::join!(
                discover(adapter, targets, advertisements, scan_error, keep),
                supervise(
                    targets,
                    refresh,
                    |id, saved| {
                        async move {
                            let keep = || saved();
                            lamp_loop(
                                adapter,
                                &id,
                                advertisements,
                                scan_error,
                                &keep,
                                update,
                                record_firmware,
                            )
                            .await;
                        }
                        .boxed_local()
                    },
                    keep,
                ),
            );
            Ok(())
        })
    }

    type Advertisements = broadcast::Sender<(String, Peripheral)>;

    /// Runs one task per saved lamp, starting tasks for newly saved lamps.
    /// Each task gets a keep that turns false once its lamp is forgotten, so
    /// it stops while the others keep their connections.
    async fn supervise<'a, K: Fn() -> bool>(
        targets: &'a RefCell<Vec<String>>,
        refresh: impl Fn() -> Vec<String>,
        lamp: impl Fn(String, Box<dyn Fn() -> bool + 'a>) -> LocalBoxFuture<'a, ()>,
        keep: &'a K,
    ) {
        let mut running = Vec::new();
        let mut tasks = FuturesUnordered::new();
        while keep() {
            let ids = refresh();
            *targets.borrow_mut() = ids.clone();
            for id in ids {
                if !running.contains(&id) {
                    running.push(id.clone());
                    let saved = id.clone();
                    let keep = Box::new(move || keep() && targets.borrow().contains(&saved));
                    tasks.push(lamp(id.clone(), keep).map(move |()| id));
                }
            }
            tokio::select! {
                Some(id) = tasks.next() => running.retain(|running| running != &id),
                _ = sleep(POLL) => {}
            }
        }
        while tasks.next().await.is_some() {}
    }

    async fn discover(
        adapter: &Adapter,
        ids: &RefCell<Vec<String>>,
        advertisements: &Advertisements,
        scan_error: &RefCell<Option<String>>,
        keep: &impl Fn() -> bool,
    ) {
        let mut sightings = SightingLog::default();
        while keep() {
            let result = async {
                let mut events = adapter.events().await?;
                start(adapter, keep).await?;
                *scan_error.borrow_mut() = None;
                while keep() {
                    tokio::select! {
                        event = events.next() => match event {
                            Some(CentralEvent::ServicesAdvertisement { id, services }) => {
                                let candidate = id.to_string();
                                if selected_advertisement(&candidate, &services, &ids.borrow()) {
                                    if let Ok(peripheral) = adapter.peripheral(&id).await {
                                        let _ = advertisements.send((candidate, peripheral));
                                    }
                                }
                            }
                            Some(CentralEvent::ManufacturerDataAdvertisement { id, .. })
                                if sightings.active() =>
                            {
                                if let Ok(peripheral) = adapter.peripheral(&id).await {
                                    if let Ok(Some(props)) = peripheral.properties().await {
                                        if let Some(identity) = advertised_identity(&props) {
                                            sightings.record(id.to_string(), identity);
                                        }
                                    }
                                }
                            }
                            Some(CentralEvent::StateUpdate(state)) if state != CentralState::PoweredOn => {
                                bail!("Bluetooth unavailable; check power and BroGlow permission")
                            }
                            None => bail!("Bluetooth discovery stopped"),
                            _ => {}
                        },
                        _ = sleep(POLL) => {}
                    }
                    sightings.flush();
                }
                Ok(())
            }.await;
            // Only this shared discovery loop ever stops the scanner.
            let _ = timeout(Duration::from_secs(1), adapter.stop_scan()).await;
            if let Err(error) = result {
                *scan_error.borrow_mut() = Some(format!("{error:#}"));
            }
            let _ = wait(
                async {
                    sleep(HEARTBEAT).await;
                    Ok(())
                },
                keep,
            )
            .await;
        }
    }

    /// `ble pair` asks the running worker for setup advertisements instead of
    /// pausing it, so a new USB lamp is found while the other lamps stay connected.
    const SETUP_REQUEST_TTL_MS: u64 = 30_000;

    fn setup_request_path() -> std::path::PathBuf {
        config::config_file_path().with_file_name(".ble-setup-request")
    }

    fn sightings_path() -> std::path::PathBuf {
        config::config_file_path().with_file_name("ble-sightings.json")
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    fn fresh_request(requested: u64, now: u64) -> bool {
        now.checked_sub(requested)
            .is_some_and(|age| age < SETUP_REQUEST_TTL_MS)
    }

    /// Written only by the worker while a setup request is fresh.
    #[derive(Default, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Sightings {
        /// The worker's last write; proves it is scanning for this request.
        updated_ms: u64,
        /// CoreBluetooth ID → advertised `0xffff` identity and when it was seen.
        lamps: BTreeMap<String, (Vec<u8>, u64)>,
    }

    #[derive(Default)]
    struct SightingLog {
        request: Option<u64>,
        checked: Option<StdInstant>,
        written: Option<StdInstant>,
        lamps: BTreeMap<String, (Vec<u8>, u64)>,
    }

    impl SightingLog {
        /// Re-reads the setup request at most once per poll.
        fn active(&mut self) -> bool {
            if self.checked.is_none_or(|at| at.elapsed() >= POLL) {
                self.checked = Some(StdInstant::now());
                let request = std::fs::read_to_string(setup_request_path())
                    .ok()
                    .and_then(|text| text.trim().parse().ok())
                    .filter(|&requested| fresh_request(requested, now_ms()));
                if request != self.request {
                    // Each request starts empty: only advertisements seen for it count.
                    if request.is_none() {
                        let _ = std::fs::remove_file(sightings_path());
                    }
                    self.lamps.clear();
                    self.written = None;
                    self.request = request;
                }
            }
            self.request.is_some()
        }

        fn record(&mut self, id: String, identity: &[u8]) {
            self.lamps.insert(id, (identity.to_vec(), now_ms()));
        }

        /// Once a second while requested, even with nothing new, so `ble pair`
        /// can tell a scanning worker from a stopped one.
        fn flush(&mut self) {
            if !self.active()
                || self
                    .written
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
            {
                return;
            }
            self.written = Some(StdInstant::now());
            let sightings = Sightings {
                updated_ms: now_ms(),
                lamps: self.lamps.clone(),
            };
            let path = sightings_path();
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            if let Ok(json) = serde_json::to_vec(&sightings) {
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(tmp, path);
                }
            }
        }
    }

    async fn lamp_loop(
        adapter: &Adapter,
        id: &str,
        advertisements: &Advertisements,
        scan_error: &RefCell<Option<String>>,
        keep: &impl Fn() -> bool,
        update: &impl Fn(&str, &str, &str),
        record_firmware: &impl Fn(&str, Option<String>),
    ) {
        let publish = |state: &str, detail: &str| update(id, state, detail);
        let firmware = |version: Option<String>| record_firmware(id, version);
        while keep() {
            // Subscribe anew after each disconnect: cached/queued advertisements
            // cannot reconnect a stale native CoreBluetooth peripheral handle.
            let mut fresh = advertisements.subscribe();
            // A connected lamp stops advertising, so a link this task does not
            // hold would never be found by waiting: drive it instead.
            let discovered = match held_handle(adapter, id).await {
                Some(peripheral) => Ok(peripheral),
                None => {
                    publish(
                        "searching",
                        "Waiting for a fresh advertisement; absent lamps are retried automatically",
                    );
                    wait(
                        async {
                            loop {
                                match fresh.recv().await {
                                    Ok((candidate, peripheral)) if candidate == id => {
                                        return Ok(peripheral)
                                    }
                                    Err(broadcast::error::RecvError::Closed) => {
                                        bail!("Bluetooth discovery stopped")
                                    }
                                    _ => {}
                                }
                            }
                        },
                        keep,
                    )
                    .await
                }
            };
            match discovered {
                Ok(peripheral) => {
                    publish("connecting", "Connecting to saved lamp");
                    let result = drive(adapter, &peripheral, keep, &publish, &firmware).await;
                    // Cancelling a Rust future doesn't cancel a native pending connect.
                    let _ = timeout(Duration::from_secs(2), peripheral.disconnect()).await;
                    if let Err(error) = result {
                        if keep() {
                            publish("error", &format!("{error:#}"));
                        }
                    }
                }
                Err(_) if keep() => {
                    if let Some(error) = scan_error.borrow().as_ref() {
                        publish("error", error);
                    } else {
                        publish("searching", "Not nearby; will reconnect automatically");
                    }
                }
                Err(_) => {}
            }
            let _ = wait(
                async {
                    sleep(HEARTBEAT).await;
                    Ok(())
                },
                keep,
            )
            .await;
        }
    }

    /// The saved lamp's handle while a link to it exists: one this process
    /// holds that the lamp's task lost track of (a connect that completed after
    /// its future was cancelled), or one macOS or another app made to the paired
    /// lamp. btleplug forgets a peripheral on disconnect, so its cached handle
    /// reports either link as disconnected; CoreBluetooth's retrieval calls
    /// give a current handle instead.
    async fn held_handle(adapter: &Adapter, id: &str) -> Option<Peripheral> {
        let retrieve = |options| timeout(HEARTBEAT, adapter.retrieve_peripherals(options));
        let ours = RetrievePeripheralsOptions {
            identifiers: Some(vec![Uuid::parse_str(id).ok()?.into()]),
            services: None,
        };
        if let Ok(Ok(peripherals)) = retrieve(ours).await {
            for peripheral in peripherals {
                if let Ok(Ok(true)) = timeout(POLL, peripheral.is_connected()).await {
                    return Some(peripheral);
                }
            }
        }
        let system = RetrievePeripheralsOptions {
            identifiers: None,
            services: Some(vec![SERVICE]),
        };
        retrieve(system)
            .await
            .ok()?
            .ok()?
            .into_iter()
            .find(|peripheral| peripheral.id().to_string() == id)
    }

    fn name_payload(cfg: &Config, id: &str) -> Vec<u8> {
        let Some(name) = cfg.lamp_names.get(id).filter(|name| !name.is_empty()) else {
            return vec![0]; // Explicit reset; empty prepared writes are ignored by firmware.
        };
        let mut label = String::new();
        for ch in name.chars() {
            // The 31-byte scan response has two framing bytes and "BroGlow ".
            if label.len() + ch.len_utf8() > 21 {
                break;
            }
            label.push(ch);
        }
        label.into_bytes()
    }

    // ACK only a layout this client understands, including its access properties.
    // Compatible older or newer layouts can still run the normal lamp protocol.
    fn schema_characteristic(service: &Service) -> Option<&Characteristic> {
        let expected = [
            (STATUS, CharPropFlags::WRITE),
            (BRIGHTNESS, CharPropFlags::WRITE),
            (NAME, CharPropFlags::WRITE),
            (VERSION, CharPropFlags::READ),
            (SCHEMA, CharPropFlags::READ | CharPropFlags::WRITE),
        ];
        let chars = &service.characteristics;
        if service.uuid != SERVICE
            || !service.primary
            || chars.len() != expected.len()
            || !expected.iter().all(|&(uuid, properties)| {
                chars.iter().any(|c| {
                    c.service_uuid == SERVICE
                        && c.uuid == uuid
                        && c.properties == properties
                        && c.descriptors.is_empty()
                })
            })
        {
            return None;
        }
        chars.iter().find(|c| c.uuid == SCHEMA)
    }

    fn schema_reply(challenge: &[u8]) -> Option<[u8; 10]> {
        let mut reply: [u8; 10] = challenge.try_into().ok()?;
        if reply[..2] != [b'?', GATT_SCHEMA] {
            return None;
        }
        reply[0] = b'!';
        Some(reply)
    }

    // This optional exchange is off the path to the first applied status. A
    // missing/invalid response leaves Service Changed enabled next connection.
    async fn confirm_schema(p: &Peripheral, c: &Characteristic) {
        let _ = timeout(Duration::from_millis(750), async {
            if let Ok(challenge) = p.read(c).await {
                if let Some(reply) = schema_reply(&challenge) {
                    let _ = p.write(c, &reply, WriteType::WithResponse).await;
                }
            }
        })
        .await;
    }

    async fn with_current_services<D: Future<Output = Result<()>>>(
        id: PeripheralId,
        events: impl futures_util::Stream<Item = CentralEvent> + Unpin,
        keep: &impl Fn() -> bool,
        discover: impl Fn() -> D,
        session: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let mut changes = events.filter(|event| {
            std::future::ready(
                matches!(event, CentralEvent::DeviceServicesModified(peer) if *peer == id),
            )
        });
        // An invalidation can also fail a pending descriptor callback. The
        // central event travels separately, so allow it one poll on error.
        // One deadline covers both attempts. Never retry a cancelled future.
        wait(
            async {
                let first = discover().await;
                let change = if first.is_err() {
                    timeout(POLL, changes.next()).await.ok()
                } else {
                    changes.next().now_or_never()
                };
                match change {
                    Some(Some(_)) => discover().await,
                    Some(None) => bail!("Bluetooth event stream stopped"),
                    None => first,
                }
            },
            keep,
        )
        .await?;
        // btleplug clears its service map on invalidation. Do not write even
        // the final N through obsolete handles, or overlap a pending native
        // write with rediscovery. lamp_loop disconnects and retries this lamp.
        tokio::select! {
            biased;
            _ = changes.next() => bail!("Lamp services changed during use; reconnecting"),
            result = session => result,
        }
    }

    async fn drive(
        adapter: &Adapter,
        p: &Peripheral,
        keep: &impl Fn() -> bool,
        publish: &impl Fn(&str, &str),
        firmware: &impl Fn(Option<String>),
    ) -> Result<()> {
        wait(
            async {
                // connectPeripheral on a live link never answers; reuse it.
                if !p.is_connected().await.unwrap_or(false) {
                    p.connect().await?;
                }
                Ok(())
            },
            keep,
        )
        .await?;
        with_current_services(
            p.id(),
            adapter.events().await?,
            keep,
            || async { Ok(p.discover_services().await?) },
            drive_discovered(p, keep, publish, firmware),
        )
        .await
    }

    async fn drive_discovered(
        p: &Peripheral,
        keep: &impl Fn() -> bool,
        publish: &impl Fn(&str, &str),
        firmware: &impl Fn(Option<String>),
    ) -> Result<()> {
        let id = Uuid::parse_str(&p.id().to_string())?;
        let target = id.to_string();
        let services = p.services();
        let service = services
            .iter()
            .find(|s| s.uuid == SERVICE)
            .context("Saved device lacks the BroGlow service")?;
        let find = |uuid, flags| {
            service.characteristics.iter().find(|c| {
                c.service_uuid == SERVICE && c.uuid == uuid && c.properties.contains(flags)
            })
        };
        let characteristic = find(STATUS, CharPropFlags::WRITE)
            .context("Saved device lacks the BroGlow writable status characteristic")?;
        let brightness_characteristic = find(BRIGHTNESS, CharPropFlags::WRITE)
            .context("Saved device lacks the BroGlow writable brightness characteristic")?;
        let name_characteristic = find(NAME, CharPropFlags::WRITE)
            .context("Saved device lacks the BroGlow writable name characteristic")?;
        // Plain read, before pairing: firmware without the characteristic is
        // simply older than the version line, not an error.
        let version_characteristic = find(VERSION, CharPropFlags::READ);
        let version = match version_characteristic {
            Some(characteristic) => wait(async { Ok(p.read(characteristic).await?) }, keep)
                .await
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .filter(|text| !text.is_empty() && text.len() <= 32),
            None => None,
        };
        let schema = version
            .as_ref()
            .and_then(|_| schema_characteristic(service));
        firmware(version);
        // Set the saved brightness before any status/connection flash. This first
        // encrypted write may prompt for pairing; sample current settings again afterward.
        let initial = [config::read_config().lamp_brightness_percent(&target)];
        wait_for(async {
            let write = p.write(brightness_characteristic, &initial, WriteType::WithResponse);
            tokio::pin!(write);
            loop {
                tokio::select! {
                    result = &mut write => return Ok(result?),
                    _ = sleep(HEARTBEAT) => {
                        publish("connecting", "Waiting for an encrypted write; approve any macOS pairing request for this lamp");
                    }
                }
            }
        }, keep, Duration::from_secs(60)).await?;
        let last_brightness = Cell::new(initial[0]);
        let last_preview = Cell::new(None::<(BrightnessPreview, StdInstant)>);
        let last_name = RefCell::new(None::<Vec<u8>>);
        let mut reader = crate::state::LampReader::default();
        reader.refresh();
        let snapshot = RefCell::new((reader, StdInstant::now()));
        let pulse = RefCell::new({
            let cached = snapshot.borrow();
            crate::led::ExpiryPulse::new(
                cached.0.state.question_expiry.as_ref(),
                crate::led::current_capacity(&cached.0.state),
                chrono::Utc::now(),
            )
        });
        let pulse = &pulse;
        let setting = brightness_characteristic;
        let last_brightness = &last_brightness;
        let last_preview = &last_preview;
        let last_name = &last_name;
        let result = send_updates(
            |((byte, phase), brightness, preview, name): (_, _, _, Vec<u8>), first| async move {
                wait_for(
                    async {
                        if last_brightness.get() != brightness {
                            p.write(setting, &[brightness], WriteType::WithResponse)
                                .await
                                .context("Lamp brightness write failed")?;
                            last_brightness.set(brightness);
                        }
                        // A heartbeat must not renew a preview, and a slow
                        // preceding write must not replay an expired event.
                        if let Some(preview) = pending_preview(
                            last_preview.get().map(|(preview, _)| preview),
                            preview,
                            StdInstant::now(),
                        ) {
                            p.write(setting, &preview.payload(), WriteType::WithResponse)
                                .await
                                .context("Lamp brightness preview failed")?;
                            last_preview.set(Some((preview, StdInstant::now())));
                        }
                        p.write(characteristic, &[byte], WriteType::WithResponse)
                            .await?;
                        pulse
                            .borrow_mut()
                            .acknowledged((byte, phase), StdInstant::now());
                        if last_name.borrow().as_ref() != Some(&name) {
                            p.write(name_characteristic, &name, WriteType::WithResponse)
                                .await
                                .context("Lamp Bluetooth name write failed")?;
                            *last_name.borrow_mut() = Some(name.clone());
                        }
                        Ok(())
                    },
                    keep,
                    Duration::from_secs(3),
                )
                .await?;
                let detail = if let Some((preview, _)) = last_preview
                    .get()
                    .filter(|(preview, written)| written.elapsed() < preview.duration())
                {
                    if preview.identify {
                        "Status acknowledged; Identify scan requested".into()
                    } else {
                        format!(
                            "Status acknowledged; brightness preview {}%",
                            preview.percent
                        )
                    }
                } else {
                    format!("Status acknowledged; brightness {brightness}% applied")
                };
                publish("connected", &detail);
                if first {
                    if let Some(c) = schema {
                        confirm_schema(p, c).await;
                    }
                }
                Ok(())
            },
            || {
                // Effect ticks reuse the snapshot; state/config polling keeps its normal rate.
                let mut cached = snapshot.borrow_mut();
                if cached.1.elapsed() >= POLL {
                    cached.0.refresh();
                    cached.1 = StdInstant::now();
                }
                let state = &cached.0.state;
                let cfg = &cached.0.config;
                let preview = current_preview(id);
                // Firmware starts the preview duration when its write succeeds.
                let masked = preview.is_some()
                    || last_preview
                        .get()
                        .is_some_and(|(preview, written)| written.elapsed() < preview.duration());
                (
                    pulse.borrow_mut().sample(
                        state.question_expiry.as_ref(),
                        crate::led::current_capacity(state),
                        crate::led::status_byte(crate::state::aggregate(state, cfg.yellow_mode)),
                        masked,
                        StdInstant::now(),
                        chrono::Utc::now(),
                    ),
                    cfg.lamp_brightness_percent(&target),
                    preview,
                    name_payload(cfg, &target),
                )
            },
            keep,
            || {
                pulse
                    .borrow()
                    .poll_interval(POLL, StdInstant::now())
                    .min(POLL.saturating_sub(snapshot.borrow().1.elapsed()))
            },
        )
        .await;
        let _ = timeout(
            Duration::from_secs(1),
            p.write(characteristic, b"N", WriteType::WithResponse),
        )
        .await;
        result
    }

    async fn send_updates<T: Clone + PartialEq, F: Future<Output = Result<()>>>(
        mut write: impl FnMut(T, bool) -> F,
        read: impl Fn() -> T,
        keep: &impl Fn() -> bool,
        poll_interval: impl Fn() -> Duration,
    ) -> Result<()> {
        let mut last = None;
        let mut started = Instant::now();
        while keep() {
            // Register before reading so a concurrent slider event wakes every
            // lamp, including events arriving during an acknowledged write.
            let changed = PREVIEW_CHANGED.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let current = read();
            if due(last.as_ref(), &current, started.elapsed()) {
                // The optional schema exchange follows the first status. Its
                // latency must count toward the next heartbeat interval.
                started = Instant::now();
                write(current.clone(), last.is_none()).await?;
                last = Some(current);
            }
            tokio::select! {
                _ = &mut changed => {},
                _ = sleep(poll_interval().min(HEARTBEAT.saturating_sub(started.elapsed()))) => {},
            }
        }
        Ok(())
    }

    fn selected_advertisement(candidate: &str, services: &[Uuid], selected: &[String]) -> bool {
        selected.iter().any(|id| id == candidate) && services.contains(&SERVICE)
    }

    fn due<T: PartialEq>(last: Option<T>, current: T, elapsed: Duration) -> bool {
        last != Some(current) || elapsed >= HEARTBEAT
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Tests run on parallel threads; each gets its own runtime.
        fn test_runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
        }

        #[test]
        fn schema_ack_requires_the_exact_layout_and_a_fresh_challenge() {
            let characteristic = |uuid, properties| Characteristic {
                uuid,
                properties,
                service_uuid: SERVICE,
                descriptors: Default::default(),
            };
            let mut service = Service {
                uuid: SERVICE,
                primary: true,
                characteristics: [
                    characteristic(STATUS, CharPropFlags::WRITE),
                    characteristic(BRIGHTNESS, CharPropFlags::WRITE),
                    characteristic(NAME, CharPropFlags::WRITE),
                    characteristic(VERSION, CharPropFlags::READ),
                ]
                .into(),
            };
            assert!(schema_characteristic(&service).is_none()); // previous firmware
            let schema = characteristic(SCHEMA, CharPropFlags::READ | CharPropFlags::WRITE);
            service.characteristics.insert(schema.clone());
            assert_eq!(schema_characteristic(&service), Some(&schema));
            let extra = characteristic(Uuid::nil(), CharPropFlags::READ);
            service.characteristics.insert(extra.clone());
            assert!(schema_characteristic(&service).is_none());
            service.characteristics.remove(&extra);
            service
                .characteristics
                .remove(&characteristic(NAME, CharPropFlags::WRITE));
            service
                .characteristics
                .insert(characteristic(NAME, CharPropFlags::WRITE_WITHOUT_RESPONSE));
            assert!(schema_characteristic(&service).is_none());

            let mut request = [b'?', 1, 0, 1, 2, 3, 252, 253, 254, 255];
            assert_eq!(
                schema_reply(&request),
                Some([b'!', 1, 0, 1, 2, 3, 252, 253, 254, 255])
            );
            assert!(schema_reply(&request[..9]).is_none());
            request[1] = 2;
            assert!(schema_reply(&request).is_none());
            request[..2].copy_from_slice(&[b'!', 1]);
            assert!(schema_reply(&request).is_none());
        }

        #[test]
        fn service_invalidation_is_per_lamp_and_rediscovery_is_bounded() {
            use futures_util::stream;
            test_runtime().block_on(async {
                let id = PeripheralId::from(Uuid::from_u128(1));
                let other = PeripheralId::from(Uuid::from_u128(2));
                for (peers, attempts, usable) in [
                    (vec![other.clone()], 1, true),
                    (vec![id.clone(), other], 2, true),
                    (vec![id.clone(), id.clone()], 2, false),
                ] {
                    let calls = Cell::new(0);
                    let used = Cell::new(false);
                    let events =
                        stream::iter(peers.into_iter().map(CentralEvent::DeviceServicesModified))
                            .chain(stream::pending());
                    let result = with_current_services(
                        id.clone(),
                        events,
                        &|| true,
                        || async {
                            calls.set(calls.get() + 1);
                            Ok(())
                        },
                        async {
                            used.set(true);
                            Ok(())
                        },
                    )
                    .await;
                    assert_eq!(calls.get(), attempts);
                    assert_eq!(result.is_ok(), usable);
                    assert_eq!(used.get(), usable);
                }
            });
        }

        #[test]
        fn invalidated_discovery_can_fail_before_rediscovery() {
            use futures_util::stream;
            test_runtime().block_on(async {
                let id = PeripheralId::from(Uuid::from_u128(1));
                for (peer, attempts, usable) in [
                    (id.clone(), 2, true),
                    (PeripheralId::from(Uuid::from_u128(2)), 1, false),
                ] {
                    let calls = Cell::new(0);
                    let events = stream::iter([CentralEvent::DeviceServicesModified(peer)])
                        .chain(stream::pending());
                    let result = with_current_services(
                        id.clone(),
                        events,
                        &|| true,
                        || async {
                            calls.set(calls.get() + 1);
                            anyhow::ensure!(calls.get() > 1, "invalidated descriptor");
                            Ok(())
                        },
                        async { Ok(()) },
                    )
                    .await;
                    assert_eq!(calls.get(), attempts);
                    assert_eq!(result.is_ok(), usable);
                }
            });
        }

        #[test]
        fn service_invalidation_interrupts_an_outstanding_write() {
            test_runtime().block_on(async {
                let id = PeripheralId::from(Uuid::from_u128(1));
                let writing = Notify::new();
                let events = futures_util::stream::once(async {
                    writing.notified().await;
                    CentralEvent::DeviceServicesModified(id.clone())
                });
                tokio::pin!(events);
                let session = async {
                    writing.notify_one();
                    std::future::pending::<Result<()>>().await
                };
                let result = timeout(
                    Duration::from_secs(1),
                    with_current_services(
                        id.clone(),
                        events,
                        &|| true,
                        || async { Ok(()) },
                        session,
                    ),
                )
                .await
                .expect("must cancel the write before the pairing timeout");
                assert!(result.unwrap_err().to_string().contains("services changed"));
            });
        }

        #[test]
        fn expiry_pulse_through_ble_writer_without_radio() {
            test_runtime().block_on(async {
                for (brightness, stop_after, fail) in
                    [(0, 10, false), (37, 4, false), (100, 4, true)]
                {
                    let wall = chrono::Utc::now();
                    let event = crate::state::QuestionExpiry {
                        id: "expired".into(),
                        session_id: None,
                        occurred_at: wall.to_rfc3339(),
                    };
                    let pulse = RefCell::new(crate::led::ExpiryPulse::new(
                        None,
                        None,
                        wall - chrono::Duration::seconds(60),
                    ));
                    let clock = Cell::new(StdInstant::now());
                    // The last acknowledged lamp color can differ from the new aggregate.
                    pulse.borrow_mut().acknowledged((b'G', None), clock.get());
                    let writes = RefCell::new(Vec::new());
                    let result = send_updates(
                        |(output, applied_brightness): ((u8, Option<(u64, u8)>), u8), _| {
                            assert_eq!(applied_brightness, brightness);
                            writes.borrow_mut().push(output.0);
                            // Simulate a slow acknowledged write with a fake clock.
                            clock.set(clock.get() + Duration::from_secs(1));
                            let result = if fail && writes.borrow().len() == stop_after {
                                Err(anyhow::anyhow!("injected write failure"))
                            } else {
                                pulse.borrow_mut().acknowledged(output, clock.get());
                                Ok(())
                            };
                            std::future::ready(result)
                        },
                        || {
                            clock.set(clock.get() + Duration::from_millis(500));
                            (
                                pulse.borrow_mut().sample(
                                    Some(&event),
                                    None,
                                    b'Y',
                                    false,
                                    clock.get(),
                                    wall,
                                ),
                                brightness,
                            )
                        },
                        &|| writes.borrow().len() < stop_after,
                        || POLL,
                    )
                    .await;
                    assert_eq!(result.is_err(), fail);
                    assert_eq!(*writes.borrow(), b"GRYGRYGRYG"[..stop_after]);
                    // Disable/failure drops the connection-local animation; reconnect consumes it.
                    let mut reconnect = crate::led::ExpiryPulse::new(
                        Some(&event),
                        None,
                        wall - chrono::Duration::seconds(60),
                    );
                    assert_eq!(
                        reconnect.sample(Some(&event), None, b'Y', false, clock.get(), wall),
                        (b'Y', None)
                    );
                }
            });
        }

        #[test]
        fn effects_use_distinct_acknowledged_ticks_without_changing_brightness() {
            test_runtime().block_on(async {
                for capacity in [true, false] {
                    let wall = chrono::Utc::now();
                    let event = crate::state::CapacityAlert {
                        id: "session:turn".into(),
                        session_id: "session".into(),
                        occurred_at: wall.to_rfc3339(),
                    };
                    let pulse = RefCell::new(crate::led::ExpiryPulse::new(
                        None,
                        None,
                        wall - chrono::Duration::seconds(60),
                    ));
                    let expiry = crate::state::QuestionExpiry {
                        id: "question".into(),
                        session_id: None,
                        occurred_at: wall.to_rfc3339(),
                    };
                    let step = Duration::from_millis(if capacity { 150 } else { 50 });
                    pulse
                        .borrow_mut()
                        .acknowledged((b'G', None), StdInstant::now());
                    let writes = RefCell::new(Vec::new());
                    let acknowledged = Cell::new(None::<StdInstant>);
                    let intervals = RefCell::new(Vec::new());
                    let (pulse, writes, acknowledged) = (&pulse, &writes, &acknowledged);
                    send_updates(
                        |(output, brightness): ((u8, Option<(u64, u8)>), u8), _| async move {
                            assert_eq!(brightness, 37);
                            if let Some(at) = acknowledged.get() {
                                assert!(at.elapsed() >= step);
                            }
                            writes.borrow_mut().push(output.0);
                            // A longer write must not skip or shorten the following phase.
                            sleep(if writes.borrow().len() == 3 {
                                Duration::from_millis(220)
                            } else {
                                Duration::from_millis(5)
                            })
                            .await;
                            let at = StdInstant::now();
                            pulse.borrow_mut().acknowledged(output, at);
                            acknowledged.set(Some(at));
                            Ok(())
                        },
                        || {
                            (
                                pulse.borrow_mut().sample(
                                    (!capacity).then_some(&expiry),
                                    capacity.then_some(&event),
                                    if capacity { b'R' } else { b'G' },
                                    false,
                                    StdInstant::now(),
                                    wall,
                                ),
                                37,
                            )
                        },
                        &|| writes.borrow().len() < if capacity { 12 } else { 11 },
                        || {
                            let interval = pulse.borrow().poll_interval(POLL, StdInstant::now());
                            intervals.borrow_mut().push(interval);
                            interval
                        },
                    )
                    .await
                    .unwrap();
                    let expected: &[u8] = if capacity {
                        b"NRNRNRNRNRNR"
                    } else {
                        b"GRYGRYGRYGG"
                    };
                    assert_eq!(*writes.borrow(), expected);
                    assert!(intervals.borrow()[..expected.len() - 1]
                        .iter()
                        .all(|interval| *interval <= step));
                    assert_eq!(intervals.borrow().last(), Some(&POLL));
                }
            });
        }

        #[test]
        fn bluetooth_name_payload_fits_scan_response_without_splitting_unicode() {
            let mut cfg = Config::default();
            assert_eq!(name_payload(&cfg, "home"), [0]);
            for (label, expected) in [
                ("Home".into(), "Home".into()),
                ("a".repeat(40), "a".repeat(21)),
                ("Дом 🏠".into(), "Дом 🏠".into()),
                ("🏠".repeat(40), "🏠".repeat(5)),
                (format!("{}🏠", "a".repeat(20)), "a".repeat(20)),
            ] {
                cfg.lamp_names.insert("home".into(), label);
                let payload = name_payload(&cfg, "home");
                assert_eq!(String::from_utf8(payload.clone()).unwrap(), expected);
                assert!(payload.len() + "BroGlow ".len() + 2 <= 31);
            }
            cfg.lamp_names.insert("home".into(), String::new());
            assert_eq!(name_payload(&cfg, "home"), [0]);
        }

        #[test]
        fn name_changes_send_on_the_existing_connection_and_again_after_reconnect() {
            test_runtime().block_on(async {
                let original = Config {
                    led_enabled: true,
                    led_transport: LedTransport::Ble,
                    ble_peripherals: vec!["home".into(), "work".into()],
                    ..Config::default()
                };
                let cfg = RefCell::new(original.clone());
                let active = Cell::new(true);
                let writes = RefCell::new(Vec::new());
                let started = Instant::now();
                send_updates(
                    |value, first| {
                        writes.borrow_mut().push((value, first));
                        match writes.borrow().len() {
                            1 => {
                                cfg.borrow_mut()
                                    .lamp_names
                                    .insert("home".into(), "Home".into());
                            }
                            2 => {
                                cfg.borrow_mut().lamp_names.remove("home");
                            }
                            _ => active.set(false),
                        }
                        async { Ok(()) }
                    },
                    || (b'G', name_payload(&cfg.borrow(), "home")),
                    &|| active.get(),
                    || POLL,
                )
                .await
                .unwrap();
                assert_eq!(
                    *writes.borrow(),
                    vec![
                        ((b'G', vec![0]), true),
                        ((b'G', b"Home".to_vec()), false),
                        ((b'G', vec![0]), false),
                    ]
                );
                assert!(started.elapsed() < HEARTBEAT);
                assert_eq!(name_payload(&cfg.borrow(), "work"), [0]);
                assert!(crate::led::same_target(&original, &cfg.borrow()));
                cfg.borrow_mut()
                    .lamp_names
                    .insert("home".into(), "Offline edit".into());
                active.set(true);
                send_updates(
                    |value, first| {
                        writes.borrow_mut().push((value, first));
                        active.set(false);
                        async { Ok(()) }
                    },
                    || (b'G', name_payload(&cfg.borrow(), "home")),
                    &|| active.get(),
                    || POLL,
                )
                .await
                .unwrap();
                assert_eq!(
                    writes.borrow().last(),
                    Some(&((b'G', b"Offline edit".to_vec()), true))
                );
            });
        }

        #[test]
        fn preview_expiry_and_write_deduplication() {
            let now = StdInstant::now();
            let preview = BrightnessPreview {
                percent: 25,
                identify: false,
                requested_at: now,
            };
            assert_eq!(pending_preview(None, Some(preview), now), Some(preview));
            assert_eq!(preview.payload(), [25, 1]);
            assert_eq!(pending_preview(Some(preview), Some(preview), now), None);
            // A reconnect must not replay the last slider event after expiry.
            assert_eq!(
                pending_preview(None, Some(preview), now + PREVIEW_DURATION),
                None
            );
            let renewed = BrightnessPreview {
                requested_at: now + Duration::from_millis(500),
                ..preview
            };
            assert!(due(Some(Some(preview)), Some(renewed), Duration::ZERO));
            assert_eq!(
                pending_preview(Some(preview), Some(renewed), renewed.requested_at),
                Some(renewed)
            );
            let identify = BrightnessPreview {
                percent: 100,
                identify: true,
                requested_at: now,
            };
            assert_eq!(identify.payload(), [100, 2]);
            assert_eq!(identify.duration(), IDENTIFY_DURATION);
            assert_eq!(pending_preview(Some(identify), Some(identify), now), None);
            assert_eq!(
                pending_preview(None, Some(identify), now + PREVIEW_DURATION),
                None
            );
            // A newer slider request supersedes an older Identify request.
            assert_eq!(
                pending_preview(Some(renewed), Some(identify), renewed.requested_at),
                None
            );
        }

        #[test]
        fn preview_is_ephemeral_and_wakes_every_lamp() {
            // HOME is isolated in a subprocess, never changed underneath other
            // tests or pointed at the user's real preferences.
            let Some(test_home) = std::env::var_os("BROGLOW_PREVIEW_TEST_HOME") else {
                let home = tempfile::TempDir::new().unwrap();
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "ble::mac::tests::preview_is_ephemeral_and_wakes_every_lamp",
                    ])
                    .env("HOME", home.path())
                    .env_remove(crate::config::HOME_ENV)
                    .env("BROGLOW_PREVIEW_TEST_HOME", home.path())
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stdout)
                );
                return;
            };
            let path = config::config_file_path();
            let ids = [Uuid::from_u128(0xaa), Uuid::from_u128(0xbb)];
            let names = ids.map(|id| id.to_string());
            assert!(path.starts_with(test_home));
            preview_brightness(0);
            assert!(!path.exists(), "preview must not create configuration");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = br#"{"led_enabled":false,"led_brightness":100,"unknown":"preserve"}"#;
            std::fs::write(&path, original).unwrap();
            preview_brightness(25);
            let valid = current_preview(ids[0]);
            preview_brightness(101);
            assert_eq!(
                current_preview(ids[0]),
                valid,
                "invalid input must be ignored"
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);

            let mut cfg: Config = serde_json::from_slice(original).unwrap();
            cfg.led_enabled = true;
            cfg.led_transport = LedTransport::Ble;
            cfg.ble_peripherals = names.to_vec();
            cfg.led_brightness = 0;
            config::write_config(&cfg).unwrap();
            let configured = std::fs::read(&path).unwrap();
            let connected = || {
                names
                    .iter()
                    .map(|id| crate::led::DeviceStatus::new(id, "connected", "Write acknowledged"))
                    .collect::<Vec<_>>()
            };
            crate::led::publish_ble_status(&cfg, connected());
            let rejects = |id: &str, percent| {
                let before = std::fs::read(&path).unwrap();
                assert!(preview_lamp_brightness(id, percent).is_err());
                if percent <= 100 {
                    assert!(identify_lamp(id).is_err());
                }
                assert_eq!(std::fs::read(&path).unwrap(), before);
            };
            rejects("invalid", 100);
            rejects(&Uuid::from_u128(3).to_string(), 100);
            rejects(&names[0], 101);
            preview_lamp_brightness(&names[0].to_uppercase(), 0).unwrap();
            preview_lamp_brightness(&names[1], 100).unwrap();
            assert_eq!(current_preview(ids[0]).unwrap().payload(), [0, 1]);
            assert_eq!(current_preview(ids[1]).unwrap().payload(), [100, 1]);
            let previous = current_preview(ids[0]);
            preview_lamp_brightness(&names[0], 0).unwrap();
            assert!(
                pending_preview(previous, current_preview(ids[0]), StdInstant::now()).is_some()
            );
            preview_brightness(50);
            assert!(ids
                .iter()
                .all(|id| current_preview(*id).unwrap().percent == 50));
            preview_lamp_brightness(&names[0], 75).unwrap();
            assert_eq!(current_preview(ids[0]).unwrap().percent, 75);
            assert_eq!(current_preview(ids[1]).unwrap().percent, 50);
            identify_lamp(&names[0]).unwrap();
            assert_eq!(current_preview(ids[0]).unwrap().payload(), [100, 2]);
            assert_eq!(current_preview(ids[1]).unwrap().payload(), [50, 1]);
            let previous = current_preview(ids[0]);
            identify_lamp(&names[0]).unwrap();
            assert!(
                pending_preview(previous, current_preview(ids[0]), StdInstant::now()).is_some()
            );
            assert_eq!(std::fs::read(&path).unwrap(), configured);

            let mut devices = connected();
            devices[1].state = "searching".into();
            crate::led::publish_ble_status(&cfg, devices);
            rejects(&names[1], 100);
            let mut devices = connected();
            devices[1].updated -= 7;
            crate::led::publish_ble_status(&cfg, devices);
            rejects(&names[1], 100); // A healthy peer cannot make a stale lamp eligible.
            cfg.led_enabled = false;
            config::write_config(&cfg).unwrap();
            rejects(&names[0], 100);
            cfg.led_enabled = true;
            cfg.led_transport = LedTransport::Usb;
            config::write_config(&cfg).unwrap();
            rejects(&names[0], 100);
            std::fs::write(&path, "{corrupt").unwrap();
            rejects(&names[0], 100);
            std::fs::write(&path, &configured).unwrap();
            cfg.led_transport = LedTransport::Ble;
            crate::led::publish_ble_status(&cfg, connected());
            PREVIEW.lock().unwrap().clear();

            test_runtime().block_on(async {
                let active = Cell::new(true);
                let keep = || active.get();
                let events = RefCell::new(Vec::new());
                let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
                let mut tasks = (0..2)
                    .map(|lamp| {
                        let sent = &sent;
                        let events = &events;
                        let keep = &keep;
                        async move {
                            let last_preview = Cell::new(None);
                            send_updates(
                                |(status, brightness, preview), _| {
                                    assert_eq!((status, brightness), (b'R', 100));
                                    let next = pending_preview(
                                        last_preview.get(),
                                        preview,
                                        StdInstant::now(),
                                    );
                                    if next.is_some() {
                                        last_preview.set(next);
                                    }
                                    let payload = next.map(BrightnessPreview::payload);
                                    events.borrow_mut().push((lamp, payload));
                                    sent.send((lamp, payload)).unwrap();
                                    async { Ok(()) }
                                },
                                || (b'R', 100, current_preview(ids[lamp])),
                                keep,
                                || POLL,
                            )
                            .await
                            .unwrap();
                        }
                        .boxed_local()
                    })
                    .collect::<Vec<_>>();
                let control = async {
                    for _ in 0..2 {
                        assert!(received.recv().await.unwrap().1.is_none());
                    }
                    for _ in 0..2 {
                        preview_brightness(25);
                        let mut lamps = Vec::new();
                        for _ in 0..2 {
                            let (lamp, payload) = timeout(POLL / 2, received.recv())
                                .await
                                .expect("Notify must wake both lamps before the polling fallback")
                                .unwrap();
                            assert_eq!(payload, Some([25, 1]));
                            lamps.push(lamp);
                        }
                        lamps.sort();
                        assert_eq!(lamps, [0, 1]);
                    }
                    // Back-to-back targeted requests must both survive until their
                    // workers run, rather than overwriting one shared event.
                    preview_lamp_brightness(&names[0], 0).unwrap();
                    identify_lamp(&names[1]).unwrap();
                    let mut lamps = Vec::new();
                    for _ in 0..2 {
                        let (lamp, payload) =
                            timeout(POLL / 2, received.recv()).await.unwrap().unwrap();
                        assert_eq!(payload, Some(if lamp == 0 { [0, 1] } else { [100, 2] }));
                        lamps.push(lamp);
                    }
                    lamps.sort();
                    assert_eq!(lamps, [0, 1]);
                    sleep(PREVIEW_DURATION + POLL).await;
                    assert!(ids.iter().all(|id| current_preview(*id).is_none()));
                    active.set(false);
                    PREVIEW_CHANGED.notify_waiters();
                };
                tasks.push(control.boxed_local());
                timeout(
                    Duration::from_secs(4),
                    futures_util::future::join_all(tasks),
                )
                .await
                .unwrap();
                for lamp in 0..2 {
                    let events = events.borrow();
                    assert_eq!(
                        events
                            .iter()
                            .filter(|(id, payload)| *id == lamp && payload.is_some())
                            .count(),
                        3
                    );
                    assert!(
                        events
                            .iter()
                            .filter(|(id, payload)| *id == lamp && payload.is_none())
                            .count()
                            >= 2
                    );
                }
            });
            assert_eq!(std::fs::read(path).unwrap(), configured);
        }

        fn usb_port(path: &str, serial: Option<&str>) -> serialport::SerialPortInfo {
            serialport::SerialPortInfo {
                port_name: path.into(),
                port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                    vid: 0x303a,
                    pid: 0x1001,
                    serial_number: serial.map(Into::into),
                    manufacturer: None,
                    product: None,
                }),
            }
        }

        #[test]
        fn automatic_usb_setup_runs_once_per_attachment_and_respects_saved_lamps() {
            let lamp = usb_port("/dev/cu.lamp", Some("00:11:22:33:44:55"));
            let twin = usb_port("/dev/tty.lamp", Some("00:11:22:33:44:55"));
            let other = usb_port("/dev/cu.other", Some("AA:BB:CC:DD:EE:FF"));
            let mut watch = UsbAutoPair::default();
            let mut cfg = Config::default();
            assert_eq!(watch.observe(&[], &cfg), None);
            assert_eq!(watch.observe(&[lamp.clone(), other.clone()], &cfg), None);
            assert_eq!(
                watch.observe(&[lamp.clone(), twin.clone()], &cfg),
                Some(SetupMode::Automatic)
            );
            // Success, failure, or Forget while still attached cannot loop setup.
            cfg.usb_lamps.insert("001122334455".into(), "saved".into());
            assert_eq!(watch.observe(std::slice::from_ref(&lamp), &cfg), None);
            assert_eq!(watch.observe(&[], &cfg), None);
            assert_eq!(
                watch.observe(std::slice::from_ref(&lamp), &cfg),
                Some(SetupMode::UsbReplug)
            );
            assert_eq!(watch.observe(std::slice::from_ref(&lamp), &cfg), None);
            // A different physical board at the same path is a new attachment.
            assert_eq!(
                watch.observe(&[usb_port("/dev/cu.lamp", Some("AA:BB:CC:DD:EE:FF"))], &cfg),
                Some(SetupMode::UsbReplug)
            );

            // Restart while attached never re-adds a forgotten lamp, even if
            // another attached board initially makes the selection ambiguous.
            let mut restarted = UsbAutoPair::default();
            assert_eq!(restarted.observe(&[lamp.clone(), other], &cfg), None);
            assert_eq!(restarted.observe(&[lamp.clone(), twin], &cfg), None);
            for enabled in [false, true] {
                cfg.ble_peripherals = vec!["saved".into()];
                cfg.led_enabled = enabled;
                assert_eq!(restarted.observe(&[], &cfg), None);
                assert_eq!(restarted.observe(std::slice::from_ref(&lamp), &cfg), None);
            }
        }

        #[test]
        fn forgotten_usb_replug_respects_the_toggle_and_manual_add() {
            let identity = "001122334455";
            let mut cfg = Config::default();
            cfg.usb_lamps.insert(identity.into(), "forgotten".into());
            for enabled in [false, true] {
                cfg.auto_add_forgotten_usb = enabled;
                let lamp = usb_port("/dev/cu.lamp", Some("00:11:22:33:44:55"));
                let mut watch = UsbAutoPair::default();
                assert_eq!(watch.observe(std::slice::from_ref(&lamp), &cfg), None);
                assert_eq!(watch.observe(&[], &cfg), None);
                assert_eq!(
                    watch.observe(std::slice::from_ref(&lamp), &cfg),
                    enabled.then_some(SetupMode::UsbReplug)
                );
                assert_eq!(watch.observe(std::slice::from_ref(&lamp), &cfg), None);
                // Changing the setting while still attached is not a replug.
                cfg.auto_add_forgotten_usb = !enabled;
                assert_eq!(watch.observe(std::slice::from_ref(&lamp), &cfg), None);
                cfg.auto_add_forgotten_usb = enabled;
                assert!(already_set_up(SetupMode::Automatic, &cfg, identity));
                assert_eq!(
                    already_set_up(SetupMode::UsbReplug, &cfg, identity),
                    !enabled
                );
                assert!(!already_set_up(SetupMode::Manual, &cfg, identity));
                assert!(!already_set_up(SetupMode::UsbReplug, &cfg, "new"));
            }
            // Without a USB serial descriptor, INFO must enforce the same rule.
            let lamp = usb_port("/dev/cu.lamp", None);
            let mut watch = UsbAutoPair::default();
            assert_eq!(
                watch.observe(std::slice::from_ref(&lamp), &cfg),
                Some(SetupMode::Automatic)
            );
            assert!(already_set_up(SetupMode::Automatic, &cfg, identity));
        }

        #[test]
        fn usb_port_twins_are_one_attachment() {
            let cu = usb_port("/dev/cu.lamp", Some("00:11:22:33:44:55"));
            let tty = usb_port("/dev/tty.lamp", Some("00:11:22:33:44:55"));
            let cfg = Config {
                usb_lamps: [("001122334455".into(), "forgotten".into())].into(),
                ..Config::default()
            };
            let mut watch = UsbAutoPair::default();
            assert_eq!(watch.observe(std::slice::from_ref(&tty), &cfg), None);
            assert_eq!(watch.observe(&[cu.clone(), tty.clone()], &cfg), None);
            assert_eq!(watch.observe(std::slice::from_ref(&cu), &cfg), None);
            assert_eq!(watch.observe(&[], &cfg), None);
            assert_eq!(watch.observe(&[cu, tty], &cfg), Some(SetupMode::UsbReplug));
        }

        #[test]
        fn forgotten_usb_setup_rechecks_preference_before_saving() {
            let original = Config {
                usb_lamps: [("001122334455".into(), "forgotten".into())].into(),
                ..Config::default()
            };
            for enabled in [false, true] {
                let mut latest = original.clone();
                latest.auto_add_forgotten_usb = enabled;
                latest.extra.insert("keep".into(), 42.into());
                let before = serde_json::to_value(&latest).unwrap();
                let result = remember_usb(
                    &mut latest,
                    &original,
                    false,
                    "001122334455".into(),
                    "forgotten".into(),
                    SetupMode::UsbReplug,
                );
                assert_eq!(result.is_ok(), enabled);
                if enabled {
                    assert_eq!(latest.ble_ids(), ["forgotten"]);
                    assert!(latest.led_enabled);
                    assert_eq!(latest.led_transport, LedTransport::Ble);
                    assert_eq!(latest.extra["keep"], 42);
                } else {
                    assert_eq!(serde_json::to_value(&latest).unwrap(), before);
                    remember_usb(
                        &mut latest,
                        &original,
                        false,
                        "001122334455".into(),
                        "forgotten".into(),
                        SetupMode::Manual,
                    )
                    .unwrap();
                    assert_eq!(latest.ble_ids(), ["forgotten"]);
                    assert!(!latest.auto_add_forgotten_usb);
                }
            }
        }

        #[test]
        fn usb_identity_is_checked_before_pausing_the_bluetooth_worker() {
            let identity = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
            let mut cfg = Config {
                led_enabled: true,
                led_transport: LedTransport::Ble,
                ..Config::default()
            };
            // BLE mirroring leaves the cable free: INFO goes first, and a known
            // board ends automatic setup before any lamp is paused.
            assert!(info_before_pause(&cfg));
            cfg.usb_lamps.insert(usb_key(&identity), "saved".into());
            assert!(already_set_up(
                SetupMode::Automatic,
                &cfg,
                &usb_key(&identity)
            ));
            assert!(!already_set_up(
                SetupMode::Manual,
                &cfg,
                &usb_key(&identity)
            ));
            assert!(!already_set_up(
                SetupMode::Automatic,
                &cfg,
                &usb_key(&[0xaa; 6])
            ));
            // The USB worker owns the serial port until it is paused.
            cfg.led_transport = LedTransport::Usb;
            assert!(!info_before_pause(&cfg));
            cfg.led_enabled = false;
            assert!(info_before_pause(&cfg));
        }

        #[test]
        fn automatic_usb_setup_preserves_preferences_and_never_reenables_a_saved_lamp() {
            let original = Config {
                ble_peripherals: vec!["existing".into()],
                led_transport: LedTransport::Usb,
                ..Config::default()
            };
            let mut latest = original.clone();
            latest
                .extra
                .insert("concurrent_setting".into(), true.into());
            remember_usb(
                &mut latest,
                &original,
                true,
                "001122334455".into(),
                "existing".into(),
                SetupMode::Automatic,
            )
            .unwrap();
            assert!(!latest.led_enabled);
            assert_eq!(latest.led_transport, LedTransport::Usb);
            assert_eq!(latest.usb_lamps["001122334455"], "existing");
            assert_eq!(latest.extra["concurrent_setting"], true);

            remember_usb(
                &mut latest,
                &original,
                true,
                "aabbccddeeff".into(),
                "new".into(),
                SetupMode::Automatic,
            )
            .unwrap();
            assert!(latest.led_enabled);
            assert_eq!(latest.led_transport, LedTransport::Ble);
            assert_eq!(latest.ble_ids(), ["existing", "new"]);
            assert_eq!(latest.usb_lamps.len(), 2);
            assert_eq!(latest.extra["concurrent_setting"], true);

            let changed = serde_json::to_value(&latest).unwrap();
            assert!(remember_usb(
                &mut latest,
                &original,
                true,
                "another".into(),
                "third".into(),
                SetupMode::Automatic
            )
            .is_err());
            assert_eq!(serde_json::to_value(&latest).unwrap(), changed);
            // Manual Add lamp is an explicit request to enable an existing lamp.
            let mut disabled = original.clone();
            remember_usb(
                &mut disabled,
                &original,
                true,
                "001122334455".into(),
                "existing".into(),
                SetupMode::Manual,
            )
            .unwrap();
            assert!(disabled.led_enabled);
            assert_eq!(disabled.led_transport, LedTransport::Ble);
        }

        #[test]
        fn worker_shares_sightings_only_while_setup_asks() {
            // Same HOME isolation as the preview test.
            let Some(test_home) = std::env::var_os("BROGLOW_SIGHTINGS_TEST_HOME") else {
                let home = tempfile::TempDir::new().unwrap();
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "ble::mac::tests::worker_shares_sightings_only_while_setup_asks",
                    ])
                    .env("HOME", home.path())
                    .env_remove(crate::config::HOME_ENV)
                    .env("BROGLOW_SIGHTINGS_TEST_HOME", home.path())
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stdout)
                );
                return;
            };
            assert!(sightings_path().starts_with(test_home));
            std::fs::create_dir_all(sightings_path().parent().unwrap()).unwrap();
            let identity = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
            let mut log = SightingLog::default();
            assert!(!log.active());
            log.flush();
            assert!(!sightings_path().exists(), "no request, no file");

            let sent = now_ms();
            std::fs::write(setup_request_path(), sent.to_string()).unwrap();
            log.checked = None;
            assert!(log.active());
            log.record("new".into(), &identity);
            log.flush();
            let read: Sightings =
                serde_json::from_slice(&std::fs::read(sightings_path()).unwrap()).unwrap();
            assert!(read.updated_ms >= sent);
            assert_eq!(fresh_matches(&read, &identity, sent), ["new"]);

            std::fs::remove_file(setup_request_path()).unwrap();
            log.checked = None;
            assert!(!log.active());
            assert!(
                !sightings_path().exists(),
                "a finished request leaves nothing"
            );
            std::fs::write(setup_request_path(), "0").unwrap();
            log.checked = None;
            assert!(!log.active(), "a stale request is ignored");
        }

        #[test]
        fn running_worker_finds_a_new_usb_lamp_without_a_pause() {
            let identity = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
            let saved = "11111111-2222-3333-4444-555555555555";
            let mut cfg = Config {
                led_enabled: true,
                led_transport: LedTransport::Ble,
                ble_peripherals: vec![saved.into()],
                ..Config::default()
            };
            let status = |state: &str| crate::led::ConnectionStatus {
                state: state.into(),
                detail: String::new(),
                devices: vec![crate::led::DeviceStatus::new(saved, state, "")],
            };
            // Only a running BLE worker can look; otherwise setup pauses and scans.
            assert!(worker_can_find(&cfg, &identity, &status("connected")));
            for change in [
                |cfg: &mut Config| cfg.led_enabled = false,
                |cfg: &mut Config| cfg.led_transport = LedTransport::Usb,
                |cfg: &mut Config| cfg.ble_peripherals.clear(),
            ] {
                let mut other = cfg.clone();
                change(&mut other);
                assert!(!worker_can_find(&other, &identity, &status("connected")));
            }
            // Re-adding a lamp connected to this Mac needs it disconnected first.
            cfg.usb_lamps.insert(usb_key(&identity), saved.into());
            assert!(!worker_can_find(&cfg, &identity, &status("connected")));
            assert!(!worker_can_find(&cfg, &identity, &status("connecting")));
            assert!(worker_can_find(&cfg, &identity, &status("searching")));

            // Exact identity, seen after PAIR; every distinct ID counts.
            let mut sightings = Sightings::default();
            let sight = |sightings: &mut Sightings, id: &str, bytes: &[u8], at| {
                sightings.lamps.insert(id.into(), (bytes.to_vec(), at));
            };
            sight(&mut sightings, "stale", &identity, 99);
            sight(&mut sightings, "other", &[0xaa; 6], 100);
            sight(
                &mut sightings,
                "longer",
                &[&identity[..], &[0]].concat(),
                100,
            );
            sight(&mut sightings, "prefix", &identity[..5], 100);
            assert!(fresh_matches(&sightings, &identity, 100).is_empty());
            sight(&mut sightings, "new", &identity, 100);
            assert_eq!(fresh_matches(&sightings, &identity, 100), ["new"]);
            sight(&mut sightings, "twin", &identity, 101);
            assert_eq!(fresh_matches(&sightings, &identity, 100), ["new", "twin"]);
            assert!(fresh_request(1_000, 1_000));
            assert!(!fresh_request(1_000, 1_000 + SETUP_REQUEST_TTL_MS));
            assert!(!fresh_request(1_001, 1_000));

            // No pause: automatic setup expects lamp control still enabled.
            let original = Config {
                usb_lamps: Default::default(),
                ..cfg.clone()
            };
            let mut latest = original.clone();
            remember_usb(
                &mut latest,
                &original,
                false,
                "aa".into(),
                "new".into(),
                SetupMode::Automatic,
            )
            .unwrap();
            assert!(latest.led_enabled);
            assert_eq!(latest.ble_ids(), [saved, "new"]);
            let mut disabled = original.clone();
            disabled.led_enabled = false;
            let before = serde_json::to_value(&disabled).unwrap();
            assert!(remember_usb(
                &mut disabled,
                &original,
                false,
                "aa".into(),
                "new".into(),
                SetupMode::Automatic
            )
            .is_err());
            assert_eq!(serde_json::to_value(&disabled).unwrap(), before);
            // After a pause, someone else re-enabling lamps also wins.
            let mut enabled = original.clone();
            assert!(remember_usb(
                &mut enabled,
                &original,
                true,
                "aa".into(),
                "new".into(),
                SetupMode::Automatic
            )
            .is_err());
        }

        #[test]
        fn usb_pair_protocol_candidates_and_advertisement_identity() {
            let identity = [0x14, 0x63, 0x93, 0x92, 0x45, 0x24];
            let reply = format!("broglow_pair identity=146393924524 service={SERVICE}");
            assert_eq!(
                parse_pair_identity(&format!("{reply}\r\n")).unwrap(),
                identity
            );
            for invalid in [
                reply.replace("broglow_pair", "other_pair"),
                reply.replace("146393924524", "14639392452"),
                reply.replace("146393924524", "14AA93924524"),
                reply.replace(&SERVICE.to_string(), &STATUS.to_string()),
                format!("{reply} extra"),
            ] {
                assert!(parse_pair_identity(&invalid).is_err());
            }
            let port = |name: &str, pid| serialport::SerialPortInfo {
                port_name: name.into(),
                port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                    vid: 0x303a,
                    pid,
                    serial_number: None,
                    manufacturer: None,
                    product: None,
                }),
            };
            assert!(pair_port(None, &[]).is_err());
            assert!(pair_port(None, &[port("/dev/cu.one", 2)]).is_err());
            assert_eq!(
                pair_port(
                    None,
                    &[port("/dev/tty.one", 0x1001), port("/dev/cu.one", 0x1001)]
                )
                .unwrap(),
                "/dev/cu.one"
            );
            assert!(pair_port(
                None,
                &[port("/dev/cu.one", 0x1001), port("/dev/cu.two", 0x1001)]
            )
            .is_err());
            assert_eq!(
                pair_port(Some("/verified/path".into()), &[]).unwrap(),
                "/verified/path"
            );
            let mut props = btleplug::api::PeripheralProperties::default();
            props.services.push(SERVICE);
            props.manufacturer_data.insert(0xffff, identity.to_vec());
            assert!(identity_matches(&props, &identity));
            assert!(!identity_matches(&props, &[0, 0, 0, 0, 0, 0]));
            props.manufacturer_data.get_mut(&0xffff).unwrap().push(0);
            assert!(!identity_matches(&props, &identity));
            props.manufacturer_data.insert(0xffff, identity.to_vec());
            props.services.clear();
            assert!(!identity_matches(&props, &identity));
        }

        #[test]
        fn missing_lamp_does_not_block_another_lamps_heartbeat_or_shutdown() {
            test_runtime().block_on(async {
                let active = std::cell::Cell::new(true);
                let cleaned = std::cell::Cell::new(0);
                let writes = RefCell::new(Vec::new());
                let started = Instant::now();
                let keep = || active.get();
                let missing = async {
                    assert!(wait(std::future::pending::<Result<()>>(), &keep)
                        .await
                        .is_err());
                    cleaned.set(cleaned.get() + 1);
                };
                let nearby = async {
                    send_updates(
                        |byte, first| {
                            writes.borrow_mut().push((byte, first, started.elapsed()));
                            if writes.borrow().len() == 2 {
                                active.set(false);
                            }
                            async move {
                                if first {
                                    // Model the optional schema exchange timing out.
                                    sleep(Duration::from_millis(750)).await;
                                }
                                Ok(())
                            }
                        },
                        || b'G',
                        &keep,
                        || POLL,
                    )
                    .await
                    .unwrap();
                    cleaned.set(cleaned.get() + 1);
                };
                timeout(Duration::from_secs(4), async {
                    tokio::join!(missing, nearby)
                })
                .await
                .expect("both lamp tasks stop promptly");
                assert_eq!(cleaned.get(), 2);
                let writes = writes.borrow();
                assert_eq!(writes.len(), 2);
                assert_eq!((writes[0].0, writes[0].1), (b'G', true));
                assert!(writes[0].2 < HEARTBEAT);
                assert_eq!((writes[1].0, writes[1].1), (b'G', false));
                assert!(writes[1].2 >= HEARTBEAT);
                assert!(writes[1].2 < HEARTBEAT + 2 * POLL, "{writes:?}");
            });
        }

        #[test]
        fn saved_lamp_changes_start_and_stop_only_that_lamps_task() {
            test_runtime().block_on(async {
                let saved = RefCell::new(vec!["home".to_string(), "work".to_string()]);
                let started = RefCell::new(Vec::new());
                let stopped = RefCell::new(Vec::new());
                let active = Cell::new(true);
                let keep = || active.get();
                let targets = RefCell::new(Vec::new());
                let (saved, started, stopped) = (&saved, &started, &stopped);
                let script = async {
                    sleep(POLL * 2).await;
                    assert_eq!(*started.borrow(), ["home", "work"]);
                    saved.borrow_mut().retain(|id| id != "work");
                    sleep(POLL * 3).await;
                    assert_eq!(*stopped.borrow(), ["work"]);
                    saved.borrow_mut().push("desk".into());
                    sleep(POLL * 3).await;
                    assert_eq!(*started.borrow(), ["home", "work", "desk"]);
                    assert_eq!(*stopped.borrow(), ["work"]);
                    active.set(false);
                };
                timeout(Duration::from_secs(5), async {
                    tokio::join!(
                        supervise(
                            &targets,
                            || saved.borrow().clone(),
                            // Each lamp runs until the keep supervise hands it says stop.
                            |id, keep| {
                                started.borrow_mut().push(id.clone());
                                async move {
                                    while keep() {
                                        sleep(POLL).await;
                                    }
                                    stopped.borrow_mut().push(id);
                                }
                                .boxed_local()
                            },
                            &keep,
                        ),
                        script
                    )
                })
                .await
                .expect("supervisor stops once the worker is cancelled");
                let mut stopped = stopped.borrow().clone();
                stopped.sort();
                assert_eq!(stopped, ["desk", "home", "work"]);
            });
        }

        #[test]
        fn brightness_changes_send_without_color_change_and_resend_after_reconnect() {
            test_runtime().block_on(async {
                let active = Cell::new(true);
                let first = "11111111-2222-3333-4444-555555555555";
                let second = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
                let original = Config {
                    led_enabled: true,
                    led_transport: LedTransport::Ble,
                    ble_peripherals: vec![first.into(), second.into()],
                    ..Config::default()
                };
                let cfg = RefCell::new(original.clone());
                let writes = RefCell::new(Vec::new());
                let started = Instant::now();
                let keep = || active.get();
                send_updates(
                    |value, is_first| {
                        writes.borrow_mut().push((value, is_first));
                        if writes.borrow().len() == 1 {
                            cfg.borrow_mut().lamp_brightness.insert(first.into(), 25);
                        } else {
                            active.set(false);
                        }
                        async { Ok(()) }
                    },
                    || (b'G', cfg.borrow().lamp_brightness_percent(first)),
                    &keep,
                    || POLL,
                )
                .await
                .unwrap();
                assert_eq!(
                    *writes.borrow(),
                    vec![((b'G', 100), true), ((b'G', 25), false)]
                );
                assert_eq!(cfg.borrow().lamp_brightness_percent(second), 100);
                assert!(crate::led::same_target(&original, &cfg.borrow()));
                assert!(started.elapsed() < HEARTBEAT);
                // Reconnection samples current per-lamp settings, including an offline edit.
                cfg.borrow_mut().lamp_brightness.insert(first.into(), 50);
                active.set(true);
                send_updates(
                    |value, first| {
                        writes.borrow_mut().push((value, first));
                        active.set(false);
                        async { Ok(()) }
                    },
                    || (b'G', cfg.borrow().lamp_brightness_percent(first)),
                    &keep,
                    || POLL,
                )
                .await
                .unwrap();
                assert_eq!(writes.borrow().last(), Some(&((b'G', 50), true)));
            });
        }

        #[test]
        fn heartbeat_and_cancellation_without_radio() {
            let selected = vec!["home".into(), "work".into()];
            assert!(!selected_advertisement("other", &[SERVICE], &selected));
            assert!(!selected_advertisement("home", &[STATUS], &selected));
            assert!(selected_advertisement("home", &[SERVICE], &selected));
            assert!(selected_advertisement("work", &[SERVICE], &selected));
            assert!(due(None, b'N', Duration::ZERO));
            assert!(due(Some(b'R'), b'G', Duration::ZERO));
            assert!(!due(Some(b'G'), b'G', Duration::from_secs(1)));
            assert!(due(Some(b'G'), b'G', HEARTBEAT));
            test_runtime().block_on(async {
                let polls = std::cell::Cell::new(0);
                let keep = || {
                    polls.set(polls.get() + 1);
                    polls.get() < 2
                };
                // Same cancellation gate wraps scanning, connect, and writes.
                let result = wait(std::future::pending::<Result<()>>(), &keep).await;
                assert!(result.unwrap_err().to_string().contains("settings changed"));
                let result = wait(async { Ok(42) }, &|| true).await.unwrap();
                assert_eq!(result, 42);
            });
        }
    }
}
