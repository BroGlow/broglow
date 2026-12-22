//! `broglow flash`: write the release's ESP32-C3 images to a USB lamp with
//! espflash, no Python toolchain needed.
//!
//! The four images go to the same fixed offsets the Python tool used. NVS at
//! 0x9000 (Bluetooth bonds, lamp name) is never written, so a flashed lamp
//! reconnects without pairing again. Images come from the release layout next
//! to the executable, or from `--firmware DIR`.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use espflash::connection::{Connection, Port, ResetAfterOperation, ResetBeforeOperation};
use espflash::flasher::{FlashSize, Flasher};
use espflash::image_format::Segment;
use espflash::target::{Chip, ProgressCallbacks};
use serialport::{SerialPort, SerialPortType, UsbPortInfo};

use crate::config;

const ESPRESSIF_VID: u16 = 0x303a;
/// Native USB Serial/JTAG of the ESP32-C3 SuperMini.
const USB_JTAG_PID: u16 = 0x1001;
const NO_LAMP_REPLY: &str =
    "No BroGlow INFO reply over USB. Use --force only for a known board without BroGlow firmware.";

/// The application image; the only one carrying a version line.
const FIRMWARE_IMAGE: &str = "firmware.bin";

/// Flash offset, file name and the room before the next segment or NVS.
const IMAGES: [(u32, &str, usize); 4] = [
    (0x0000, "bootloader.bin", 0x8000),
    (0x8000, "partitions.bin", 0x1000),
    (0xE000, "boot_app0.bin", 0x2000),
    (0x10000, FIRMWARE_IMAGE, 0x140000),
];

/// Release images the same build wrote; the firmware's own version string.
#[derive(Debug)]
pub struct Images {
    pub version: String,
    segments: Vec<(u32, Vec<u8>)>,
}

#[derive(clap::Args)]
pub struct FlashArgs {
    /// Serial device path; otherwise require exactly one ESP32 303a:1001.
    #[arg(long)]
    port: Option<String>,
    /// Directory with the four release images (default: the ones installed next
    /// to this executable).
    #[arg(long)]
    firmware: Option<PathBuf>,
    /// Allow a downgrade, reinstall, or a board without recognized BroGlow firmware.
    #[arg(long)]
    force: bool,
    /// Flash without an interactive prompt.
    #[arg(long)]
    yes: bool,
}

/// Where a release puts the images, relative to the executable: Homebrew's
/// pkgshare, the Mac app bundle, the Mac package and the Windows archive.
pub fn bundled_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    bundled_dir_from(exe.parent()?)
}

fn bundled_dir_from(bin: &Path) -> Option<PathBuf> {
    [
        "../share/broglow/firmware/esp32-c3-supermini",
        // Homebrew's pkgshare includes the formula name, including any @VERSION.
        concat!(
            "../share/broglow@",
            env!("CARGO_PKG_VERSION"),
            "/firmware/esp32-c3-supermini"
        ),
        "../Resources/firmware/esp32-c3-supermini",
        "../firmware/esp32-c3-supermini",
        "firmware/esp32-c3-supermini",
    ]
    .iter()
    .map(|relative| bin.join(relative))
    .find(|dir| IMAGES.iter().all(|(_, name, _)| dir.join(name).is_file()))
}

/// Copy the four images (nothing else) into `destination`.
#[cfg(target_os = "macos")]
pub fn copy_images(source: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    for (_, name, _) in IMAGES {
        std::fs::copy(source.join(name), destination.join(name))
            .with_context(|| format!("Copying firmware image {name}"))?;
    }
    Ok(())
}

pub fn load(dir: &Path) -> Result<Images> {
    let mut segments = Vec::new();
    for (offset, name, room) in IMAGES {
        let path = dir.join(name);
        let data = std::fs::read(&path)
            .with_context(|| format!("Reading firmware image {}", path.display()))?;
        anyhow::ensure!(
            !data.is_empty() && data.len() <= room,
            "{name} is {} bytes; expected 1..={room}",
            data.len()
        );
        segments.push((offset, data));
    }
    let version = firmware_version(&segments[3].1)
        .with_context(|| format!("{} has no version line", dir.join(FIRMWARE_IMAGE).display()))?;
    Ok(Images { version, segments })
}

/// The firmware prints one literal `version=X.Y.Z\n`; find it in the image.
fn firmware_version(image: &[u8]) -> Option<String> {
    let start = image.windows(8).position(|w| w == b"version=")? + 8;
    let end = image[start..].iter().position(|&b| b == b'\n')?;
    let version = std::str::from_utf8(&image[start..start + end]).ok()?;
    (!version.is_empty()
        && version.len() <= 32
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'))
    .then(|| version.to_string())
}

/// What one flash attempt did; the CLI prints it, the tray shows it.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The lamp already reports the bundled version; nothing was written.
    UpToDate(String),
    Cancelled,
    /// Written, reset and verified: the lamp now reports this version.
    Flashed(String),
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::UpToDate(version) => write!(f, "Lamp already runs firmware {version}."),
            Outcome::Cancelled => write!(f, "Flash cancelled; nothing was written."),
            Outcome::Flashed(version) => write!(f, "Flashed and verified firmware {version}."),
        }
    }
}

/// The version of the images installed next to this executable, if any.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn bundled_version() -> Option<String> {
    static VERSION: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VERSION
        .get_or_init(|| {
            let image = std::fs::read(bundled_dir()?.join(FIRMWARE_IMAGE)).ok()?;
            firmware_version(&image)
        })
        .clone()
}

pub fn run(args: FlashArgs) -> Result<()> {
    let mut confirm = |current: &str, next: &str| {
        println!("Flash: firmware {current} -> {next}");
        if args.yes {
            return Ok(true);
        }
        prompt()
    };
    let mut last = 0;
    let mut report = |done: usize, total: usize| {
        let percent = done * 100 / total.max(1);
        if percent / 10 > last / 10 || (percent == 100 && last != 100) {
            println!("  {percent}%");
            last = percent;
        }
    };
    let outcome = update(
        args.port,
        args.firmware,
        if args.force {
            FlashMode::Force
        } else {
            FlashMode::Update
        },
        &mut confirm,
        &mut report,
    )?;
    println!("{outcome}");
    Ok(())
}

/// Compare both legacy 1.X.Y and date-based YYYY.MM.DD[.revision] numerically.
fn firmware_number(version: &str) -> Option<[u32; 4]> {
    let mut parts = version.split('.');
    let (a, b, c) = (parts.next()?, parts.next()?, parts.next()?);
    let rev = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let values = [
        a.parse::<u32>().ok()?,
        b.parse().ok()?,
        c.parse().ok()?,
        rev.unwrap_or("0").parse().ok()?,
    ];
    // A truncated year must not look like a legacy release. All pre-date
    // releases used 1.x.y. Date fields are fixed width, including leading zeros.
    if a == "1" {
        if rev.is_some()
            || (b.len() > 1 && b.starts_with('0'))
            || (c.len() > 1 && c.starts_with('0'))
        {
            return None;
        }
    } else {
        if a.len() != 4 || b.len() != 2 || c.len() != 2 || values[0] < 1000 {
            return None;
        }
        chrono::NaiveDate::from_ymd_opt(values[0] as i32, values[1], values[2])?;
    }
    Some(values)
}

pub enum FlashMode {
    Update,
    /// The lamp whose identity and version were shown in the tray.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    UpdateLamp(String, LampInfo),
    /// The GUI's "Flash new board" applies only to the same unrecognized port.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    NewBoard(String),
    /// Only the CLI's explicit --force can replace known, newer firmware.
    Force,
}

impl FlashMode {
    /// Only explicit CLI recovery may ignore foreign firmware output. Always
    /// propagate transport errors, even in recovery mode.
    fn before_write(
        &self,
        preflight: Option<LampInfo>,
        mut probe: impl FnMut() -> std::io::Result<InfoReply>,
    ) -> Result<Option<LampInfo>> {
        let reply = probe()?;
        if matches!(self, Self::Force) && matches!(reply, InfoReply::Unrecognized) {
            return Ok(None);
        }
        let info = reply.checked()?;
        // UpdateLamp compares the tray's earlier probe in should_write. For
        // CLI and Check and update, get both replies on this open port.
        if matches!(self, Self::Update) && info.is_some() {
            let other = match preflight {
                Some(lamp) => Some(lamp),
                None => probe()?.checked()?,
            };
            anyhow::ensure!(
                other == info,
                "Inconsistent lamp INFO replies. Reconnect the lamp and retry."
            );
        }
        Ok(info)
    }

    /// False means the installed version already matches. Refusals explain why.
    fn should_write(&self, info: Option<&LampInfo>, target: &str) -> Result<bool> {
        match self {
            Self::Force => return Ok(true),
            #[cfg(any(target_os = "macos", target_os = "windows", test))]
            Self::UpdateLamp(_, expected) => anyhow::ensure!(
                info == Some(expected),
                "The USB lamp or its firmware changed. Check the lamp again."
            ),
            #[cfg(any(target_os = "macos", target_os = "windows", test))]
            Self::NewBoard(_) => {
                anyhow::ensure!(
                    info.is_none(),
                    "BroGlow now recognizes this lamp. Check its firmware again."
                );
                return Ok(true);
            }
            Self::Update => {}
        }
        let lamp = info.context(NO_LAMP_REPLY)?;
        if lamp.version.as_deref() == Some(target) {
            return Ok(false);
        }
        let next = firmware_number(target).with_context(|| {
            format!("Cannot compare firmware version {target}. Use --force to override.")
        })?;
        let Some(current) = &lamp.version else {
            return Ok(true); // Older BroGlow firmware replied with just its identity.
        };
        let installed = firmware_number(current).with_context(|| {
            format!("Cannot compare firmware version {current}. Use --force to override.")
        })?;
        anyhow::ensure!(
            installed <= next,
            "The lamp runs firmware {current}, newer than {target}. Use --force only for an intentional downgrade."
        );
        Ok(installed < next)
    }
}

/// Flash the bundled (or `dir`) images onto the single USB lamp (or `port`).
/// `confirm` sees the current and new versions before anything is written;
/// `report` gets bytes written out of the total. Lamp mirroring is paused for
/// the duration and restored afterwards, even on failure.
pub fn update(
    port: Option<String>,
    dir: Option<PathBuf>,
    mode: FlashMode,
    confirm: &mut dyn FnMut(&str, &str) -> Result<bool>,
    report: &mut dyn FnMut(usize, usize),
) -> Result<Outcome> {
    let dir = dir.or_else(bundled_dir).context(
        "No firmware images next to this executable; pass --firmware DIR with the release images",
    )?;
    let images = load(&dir)?;
    let path = match port {
        Some(path) => path,
        None => usb_lamp_port()?,
    };
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    if let FlashMode::NewBoard(expected) | FlashMode::UpdateLamp(expected, _) = &mode {
        anyhow::ensure!(
            expected == &path,
            "USB device changed. Check the board again."
        );
    }
    // Only USB mirroring holds the cable. Otherwise answer "up to date" from a
    // plain INFO first, so a Bluetooth lamp never disconnects for a check.
    let cfg = config::read_config();
    let cable_held = cfg.led_enabled && cfg.led_transport == config::LedTransport::Usb;
    let preflight = if !cable_held && matches!(mode, FlashMode::Update) {
        let mut serial = open_lamp(&path)?;
        let info = lamp_info(&mut serial)?.checked()?.context(NO_LAMP_REPLY)?;
        if !mode.should_write(Some(&info), &images.version)? {
            return Ok(Outcome::UpToDate(images.version));
        }
        Some((serial, info))
    } else {
        None
    };
    // Mirroring may hold the cable; pause it until the lamp is back.
    let resume = pause_mirroring()?;
    let result = flash_lamp(&path, preflight, &images, mode, confirm, report);
    if resume {
        config::update_config(|cfg| {
            cfg.led_enabled = true;
            Ok(())
        })
        .context("Flashing finished, but lamp control could not be re-enabled")?;
    }
    result
}

fn flash_lamp(
    path: &str,
    preflight: Option<(Port, LampInfo)>,
    images: &Images,
    mode: FlashMode,
    confirm: &mut dyn FnMut(&str, &str) -> Result<bool>,
    report: &mut dyn FnMut(usize, usize),
) -> Result<Outcome> {
    let (mut serial, previous) = match preflight {
        Some((serial, info)) => (serial, Some(info)),
        None => (open_lamp(path)?, None),
    };
    // Recheck after pausing mirroring. The tray's probe may be stale.
    let info = mode.before_write(previous, || lamp_info(&mut serial))?;
    if !mode.should_write(info.as_ref(), &images.version)? {
        return Ok(Outcome::UpToDate(images.version.clone()));
    }
    let current_label = info
        .as_ref()
        .and_then(|lamp| lamp.version.as_deref())
        .unwrap_or("unknown");
    if !confirm(current_label, &images.version)? {
        return Ok(Outcome::Cancelled);
    }
    // A replacement board can take the same path during confirmation.
    // Hand the open port to espflash so the write stays on the checked device.
    write(serial, path, images, report)?;
    // The lamp re-enumerates after the reset; then it must report the new version.
    let deadline = Instant::now() + Duration::from_secs(20);
    let flashed = loop {
        match open_lamp(path).and_then(|mut serial| {
            lamp_info(&mut serial)?
                .checked()?
                .context("No BroGlow INFO reply")
        }) {
            Ok(lamp) => {
                if let Some(expected) = &info {
                    anyhow::ensure!(
                        lamp.identity == expected.identity,
                        "A different lamp answered after flashing"
                    );
                }
                break lamp
                    .version
                    .context("Flashed, but the lamp reports no firmware version")?;
            }
            Err(e) if Instant::now() >= deadline => {
                return Err(e.context("The flashed lamp did not answer INFO within 20 seconds"))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    };
    anyhow::ensure!(
        flashed == images.version,
        "Flashed, but the lamp reports firmware {flashed} instead of {}",
        images.version
    );
    Ok(Outcome::Flashed(flashed))
}

/// Exactly one native ESP32 USB candidate; INFO then proves the firmware.
pub fn usb_lamp_port() -> Result<String> {
    let mut candidates: Vec<String> = serialport::available_ports()?
        .into_iter()
        .filter(|p| {
            matches!(&p.port_type, SerialPortType::UsbPort(usb)
                if usb.vid == ESPRESSIF_VID && usb.pid == USB_JTAG_PID)
        })
        .map(|p| p.port_name)
        // macOS lists each device twice; cu.* opens without waiting for carrier.
        .filter(|name| !name.contains("/tty."))
        .collect();
    anyhow::ensure!(
        candidates.len() == 1,
        "Expected one ESP32 USB candidate (303a:1001), found {}. Attach the lamp's data cable or use --port",
        candidates.len()
    );
    Ok(candidates.remove(0))
}

/// Disable mirroring while the cable is in use; true when it must be re-enabled.
fn pause_mirroring() -> Result<bool> {
    if !config::read_config().led_enabled {
        return Ok(false); // Never create config.json just to flash.
    }
    config::update_config(|cfg| {
        cfg.led_enabled = false;
        Ok(())
    })?;
    Ok(true)
}

/// A paused worker releases the port within its next poll; keep trying briefly.
fn open_lamp(path: &str) -> Result<Port> {
    open_lamp_within(path, Duration::from_secs(8))
}

fn open_lamp_within(path: &str, retry: Duration) -> Result<Port> {
    let deadline = Instant::now() + retry;
    loop {
        match serialport::new(path, 115_200)
            .timeout(Duration::from_millis(100))
            .open_native()
        {
            Ok(mut serial) => {
                serial.write_data_terminal_ready(true)?;
                serial.clear(serialport::ClearBuffer::Input)?;
                return Ok(serial);
            }
            Err(e) if Instant::now() >= deadline => {
                return Err(anyhow::Error::new(e).context(format!(
                    "Opening USB lamp at {path}; close serial monitors and other BroGlow sessions"
                )))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// What the lamp on USB answered to INFO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LampInfo {
    /// Twelve hex digits of the base MAC, the key of `config.usb_lamps`.
    pub identity: String,
    /// `None` from older BroGlow firmware that only prints the pair line.
    pub version: Option<String>,
}

/// Ask the single USB lamp once, without retries or pausing anything; the tray
/// does this in the background so Lamp details can name the lamp and its version.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn probe(path: &str) -> Result<Option<LampInfo>> {
    lamp_info(&mut open_lamp_within(path, Duration::ZERO)?)?.checked()
}

enum InfoReply {
    Silent,
    Unrecognized,
    Lamp(LampInfo),
}

impl InfoReply {
    // Only a completed, silent probe can enable Flash new board.
    fn checked(self) -> Result<Option<LampInfo>> {
        match self {
            Self::Silent => Ok(None),
            Self::Unrecognized => bail!("Unexpected or incomplete USB INFO reply. Check the board and cable before retrying."),
            Self::Lamp(lamp) => Ok(Some(lamp)),
        }
    }
}

fn lamp_info(port: &mut (impl Read + Write)) -> std::io::Result<InfoReply> {
    port.write_all(b"INFO\n")?;
    port.flush()?;
    read_lamp_info(port, Duration::from_secs(5))
}

fn read_lamp_info(mut port: impl Read, timeout: Duration) -> std::io::Result<InfoReply> {
    let deadline = Instant::now() + timeout;
    let mut paired: Option<(String, Instant)> = None;
    let mut line = Vec::new();
    let mut received = false;
    let mut boot_version = false;
    while Instant::now() < deadline {
        let mut byte = [0];
        match port.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => {
                received = true;
                if let Some((identity, _)) = paired {
                    // INFO prints contiguous lines. Never discard an unexpected
                    // second line and then treat the reply as versionless.
                    let Some(version) = line
                        .strip_prefix(b"version=")
                        .and_then(|v| std::str::from_utf8(v).ok())
                        .map(|v| v.trim_end_matches('\r'))
                        .filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
                    else {
                        return Ok(InfoReply::Unrecognized);
                    };
                    return Ok(InfoReply::Lamp(LampInfo {
                        identity,
                        version: Some(version.to_owned()),
                    }));
                }
                if line.starts_with(b"broglow_pair") {
                    let Some(identity) = std::str::from_utf8(&line)
                        .ok()
                        .and_then(|s| crate::ble::usb_pair_identity(s).ok())
                    else {
                        return Ok(InfoReply::Unrecognized);
                    };
                    paired = Some((identity.to_owned(), Instant::now()));
                } else if line.starts_with(b"version=") {
                    boot_version = true;
                }
                line.clear();
            }
            Ok(1) => {
                if line.len() >= 256 {
                    return Ok(InfoReply::Unrecognized);
                }
                line.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e),
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "USB serial connection closed before the firmware reply",
                ))
            }
            _ => {}
        }
        // Older firmware answers INFO with the pair line only.
        if let Some((identity, at)) = &paired {
            if at.elapsed() > Duration::from_millis(500) && line.is_empty() && !boot_version {
                return Ok(InfoReply::Lamp(LampInfo {
                    identity: identity.clone(),
                    version: None,
                }));
            }
        }
    }
    Ok(if received || !line.is_empty() {
        InfoReply::Unrecognized
    } else {
        InfoReply::Silent
    })
}

/// Progress as bytes written over the whole image set.
/// espflash counts chunks per segment; convert to bytes using the segment sizes.
struct Progress<'a> {
    sizes: Vec<(u32, usize)>,
    done: usize,
    segment: usize,
    chunks: usize,
    total: usize,
    report: &'a mut dyn FnMut(usize, usize),
}

impl ProgressCallbacks for Progress<'_> {
    fn init(&mut self, addr: u32, chunks: usize) {
        self.segment = self
            .sizes
            .iter()
            .find(|(a, _)| *a == addr)
            .map_or(0, |(_, size)| *size);
        self.chunks = chunks.max(1);
    }
    fn update(&mut self, current: usize) {
        let written = self.segment * current.min(self.chunks) / self.chunks;
        (self.report)(self.done + written, self.total);
    }
    fn verifying(&mut self) {}
    fn finish(&mut self, _skipped: bool) {
        self.done += self.segment;
        (self.report)(self.done, self.total);
    }
}

/// Enter download mode, check the chip and flash size, write and verify every
/// image, then reset into the new firmware using the same port that answered INFO.
fn write(
    serial: Port,
    path: &str,
    images: &Images,
    report: &mut dyn FnMut(usize, usize),
) -> Result<()> {
    let info = serialport::available_ports()?
        .into_iter()
        .find(|p| p.port_name == path)
        .and_then(|p| match p.port_type {
            SerialPortType::UsbPort(usb) => Some(usb),
            _ => None,
        })
        .unwrap_or(UsbPortInfo {
            vid: 0,
            pid: 0,
            serial_number: None,
            manufacturer: None,
            product: None,
        });
    let connection = Connection::new(
        serial,
        info,
        ResetAfterOperation::HardReset,
        ResetBeforeOperation::DefaultReset,
        115_200,
    );
    let mut flasher = Flasher::connect(connection, true, true, false, None, None)
        .context("Entering download mode; unplug and replug the lamp, then retry")?;
    let chip = flasher.chip();
    anyhow::ensure!(
        chip == Chip::Esp32c3,
        "Connected chip is {chip:?}, not an ESP32-C3; not flashing"
    );
    let size = flasher.flash_detect().context("Reading the flash size")?;
    anyhow::ensure!(
        size == Some(FlashSize::_4Mb),
        "Flash size is {size:?}, not 4 MB; the partition table needs 4 MB"
    );
    let segments: Vec<Segment<'_>> = images
        .segments
        .iter()
        .map(|(addr, data)| Segment::new(*addr, data))
        .collect();
    let mut progress = Progress {
        sizes: images
            .segments
            .iter()
            .map(|(addr, data)| (*addr, data.len()))
            .collect(),
        done: 0,
        segment: 0,
        chunks: 1,
        total: images.segments.iter().map(|(_, d)| d.len()).sum(),
        report,
    };
    flasher
        .write_bins_to_flash(&segments, &mut progress)
        .context("Writing the firmware images")?;
    flasher
        .connection()
        .reset_after(true, chip)
        .context("Resetting the lamp into the new firmware")?;
    Ok(())
}

fn prompt() -> Result<bool> {
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "No terminal to confirm on; pass --yes to flash"
    );
    print!("Write the firmware now? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lamp(version: Option<&str>) -> LampInfo {
        LampInfo {
            identity: "001122334455".into(),
            version: version.map(str::to_owned),
        }
    }

    #[test]
    fn ordinary_flash_only_installs_newer_firmware() {
        let update = |current, target| FlashMode::Update.should_write(Some(&lamp(current)), target);
        for (older, newer) in [
            ("1.9.9", "1.10.0"),
            ("1.2.0", "2026.10.27"),
            ("2026.10.27", "2026.12.22"),
            ("2026.12.22", "2026.12.22.1"),
            ("2026.12.22.2", "2026.12.22.10"),
        ] {
            assert!(update(Some(older), newer).unwrap());
            assert!(!update(Some(newer), newer).unwrap());
            assert!(update(Some(newer), older)
                .unwrap_err()
                .to_string()
                .contains("newer"));
        }
        assert!(!update(Some("2026.12.22.0"), "2026.12.22").unwrap());
        assert!(update(None, "2026.12.22").unwrap());
        let invalid: Vec<&str> =
            serde_json::from_str(include_str!("../tests/invalid-firmware-versions.json")).unwrap();
        for version in invalid {
            assert!(update(Some(version), "2026.12.22").is_err(), "{version}");
            assert!(update(Some("1.2.0"), version).is_err(), "{version}");
        }
    }

    #[test]
    fn update_rejects_another_lamp_or_changed_version_on_the_same_port() {
        let original = lamp(Some("2026.10.27"));
        let mode = FlashMode::UpdateLamp("test".into(), original.clone());
        let check = |reply: &LampInfo| mode.should_write(Some(reply), "2026.12.23");
        assert!(check(&original).unwrap());
        assert!(check(&lamp(None)).is_err());
        assert!(check(&lamp(Some("2026.12.22"))).is_err());
        let mut replacement = original;
        replacement.identity = "112233445566".into();
        assert!(check(&replacement).is_err());
    }

    #[test]
    fn flash_new_board_is_not_a_downgrade_override() {
        let target = "2026.10.27";
        let new_board = FlashMode::NewBoard("test-port".into());
        assert!(FlashMode::Update.should_write(None, target).is_err());
        assert!(new_board.should_write(None, target).unwrap());
        for version in [
            None,
            Some("1.2.0"),
            Some(target),
            Some("2026.12.22"),
            Some("preview"),
        ] {
            let reply = lamp(version);
            assert!(new_board.should_write(Some(&reply), target).is_err());
            assert!(FlashMode::Force.should_write(Some(&reply), target).unwrap());
        }
    }

    struct Silent;
    impl Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(1));
            Err(std::io::ErrorKind::TimedOut.into())
        }
    }

    const PAIR: &str =
        "broglow_pair identity=001122334455 service=7d2ea28a-f7bd-485a-bd9d-92ad6ecfe93e\r\n";

    fn checked_reply(port: impl Read, timeout: Duration) -> Result<Option<LampInfo>> {
        read_lamp_info(port, timeout)?.checked()
    }

    #[test]
    fn only_cli_force_recovers_foreign_output_and_never_ignores_io_errors() {
        for line in ["version: 1.0\n", &"x".repeat(257), "unrelated firmware\n"] {
            let probe = || read_lamp_info(line.as_bytes().chain(Silent), Duration::from_millis(50));
            assert!(FlashMode::Update.before_write(None, probe).is_err());
            assert!(FlashMode::NewBoard("test".into())
                .before_write(None, probe)
                .is_err());
            let info = FlashMode::Force.before_write(None, probe).unwrap();
            assert_eq!(info, None);
            assert!(FlashMode::Force
                .should_write(info.as_ref(), "2026.12.23")
                .unwrap());
        }
        assert!(FlashMode::Force
            .before_write(None, || read_lamp_info(&b""[..], Duration::from_secs(1)))
            .is_err());
        assert!(FlashMode::Force
            .before_write(None, || Err(std::io::ErrorKind::BrokenPipe.into()))
            .is_err());
        let current = lamp(Some("2027.01.01"));
        assert_eq!(
            FlashMode::Force
                .before_write(None, || Ok(InfoReply::Lamp(current.clone())))
                .unwrap(),
            Some(current)
        );
    }

    #[test]
    fn usb_exchange_checks_the_preflight_against_the_fresh_reply() {
        struct Usb<'a> {
            replies: std::array::IntoIter<&'a [u8], 2>,
            pending: &'a [u8],
        }
        impl Write for Usb<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                assert_eq!(data, b"INFO\n");
                assert!(self.pending.is_empty());
                self.pending = self.replies.next().expect("unexpected extra INFO");
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Read for Usb<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.pending.read(buf)
            }
        }
        let old = format!("{PAIR}version=2026.10.27\r\n");
        let check = |second: &str| -> Result<bool> {
            let mut port = Usb {
                replies: [old.as_bytes(), second.as_bytes()].into_iter(),
                pending: &[],
            };
            let prior = lamp_info(&mut port)?.checked()?;
            let info = FlashMode::Update.before_write(prior, || lamp_info(&mut port))?;
            assert_eq!(port.replies.len(), 0);
            FlashMode::Update.should_write(info.as_ref(), "2026.12.23.1")
        };
        assert!(check(&old).unwrap());
        assert!(check(&old.replace("001122334455", "112233445566")).is_err());
        assert!(check(&old.replace("10.27", "12.22")).is_err());
        assert!(check(&old.replace("version=", "ersion=")).is_err());
        assert!(check(PAIR).is_err()); // Cable closed mid-reply.
    }

    #[test]
    fn versioned_update_requires_two_matching_replies() {
        let first = lamp(Some("2026.10.27"));
        let verify = |second| {
            let mut replies = [InfoReply::Lamp(first.clone()), second].into_iter();
            let result = FlashMode::Update.before_write(None, || Ok(replies.next().unwrap()));
            assert_eq!(replies.len(), 0);
            result
        };
        assert_eq!(
            verify(InfoReply::Lamp(first.clone())).unwrap(),
            Some(first.clone())
        );
        assert!(verify(InfoReply::Lamp(LampInfo {
            identity: "112233445566".into(),
            ..first.clone()
        }))
        .is_err());
        for version in [None, Some("2026.12.22"), Some("2027.01.01")] {
            assert!(verify(InfoReply::Lamp(lamp(version))).is_err());
        }
        assert!(verify(InfoReply::Silent).is_err());
        assert!(verify(InfoReply::Unrecognized).is_err());
    }

    #[test]
    fn legacy_update_requires_two_matching_identity_only_replies() {
        let legacy = || InfoReply::Lamp(lamp(None));
        let verify = |second| {
            let mut replies = [legacy(), second].into_iter();
            let result = FlashMode::Update.before_write(None, || Ok(replies.next().unwrap()));
            assert_eq!(replies.len(), 0);
            result
        };
        assert_eq!(verify(legacy()).unwrap(), Some(lamp(None)));
        assert!(verify(InfoReply::Lamp(lamp(Some("2027.01.01")))).is_err());
        assert!(verify(InfoReply::Lamp(LampInfo {
            identity: "112233445566".into(),
            version: None
        }))
        .is_err());
        assert!(verify(InfoReply::Silent).is_err());
        assert!(verify(InfoReply::Unrecognized).is_err());
    }

    #[test]
    fn damaged_version_is_not_a_legacy_lamp() {
        for line in ["ersion=2027.01.01\n", "v\n", "\n", PAIR] {
            let reply = format!("{PAIR}{line}");
            assert!(
                checked_reply(reply.as_bytes().chain(Silent), Duration::from_secs(1)).is_err(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn truncated_identity_is_not_silence() {
        for line in [
            "broglow_pai\n",
            "bro",
            "roglow_pair identity=001122334455\n",
        ] {
            assert!(
                checked_reply(line.as_bytes().chain(Silent), Duration::from_millis(50)).is_err(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn info_distinguishes_silence_from_a_bad_or_interrupted_reply() {
        let pair = PAIR;
        let read =
            |text: &str| checked_reply(text.as_bytes().chain(Silent), Duration::from_secs(2));
        assert_eq!(
            read(&format!("version=boot\n{pair}version=2026.12.22\r\n")).unwrap(),
            Some(lamp(Some("2026.12.22")))
        );
        assert_eq!(read(pair).unwrap(), Some(lamp(None)));
        assert_eq!(
            checked_reply(Silent, Duration::from_millis(10)).unwrap(),
            None
        );
        assert!(
            checked_reply(pair.as_bytes(), Duration::from_secs(1)).is_err(),
            "EOF"
        );
        assert!(read(&pair.replace("001122334455", "invalid")).is_err());
        assert!(read(&pair.replace("7d2ea28a", "7d2ea28b")).is_err());
        assert!(read(&format!("{pair}version=\n")).is_err());
        assert!(read(&format!("{pair}version\n")).is_err());
        assert!(read(&"x".repeat(257)).is_err());
        for partial in ["broglow_pair identity=0011", "version=2026.12.22\n"] {
            assert!(
                checked_reply(partial.as_bytes().chain(Silent), Duration::from_millis(50)).is_err()
            );
        }
    }

    fn write_images(dir: &Path, version: &str) {
        for (_, name, _) in IMAGES {
            let data = if name == FIRMWARE_IMAGE {
                format!("\0\0lamp=%s\nversion={version}\nother").into_bytes()
            } else {
                vec![0xAA; 64]
            };
            std::fs::write(dir.join(name), data).unwrap();
        }
    }

    #[test]
    fn homebrew_finds_only_complete_images_for_this_formula() {
        let keg = tempfile::tempdir().unwrap();
        let bin = keg.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let images = |formula: &str| {
            let dir = bin
                .join("../share")
                .join(formula)
                .join("firmware/esp32-c3-supermini");
            std::fs::create_dir_all(&dir).unwrap();
            write_images(&dir, "1.2.3");
            dir
        };
        images("broglow@0.0.0");
        assert!(bundled_dir_from(&bin).is_none());

        let pinned = images(&format!("broglow@{}", env!("CARGO_PKG_VERSION")));
        assert_eq!(bundled_dir_from(&bin).as_ref(), Some(&pinned));
        std::fs::remove_file(pinned.join("partitions.bin")).unwrap();
        assert!(bundled_dir_from(&bin).is_none());

        let latest = images("broglow");
        assert_eq!(bundled_dir_from(&bin), Some(latest));
    }

    #[test]
    fn images_load_with_their_version_and_reject_oversized_or_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        write_images(dir.path(), "1.2.3");
        let images = load(dir.path()).unwrap();
        assert_eq!(images.version, "1.2.3");
        assert_eq!(
            images.segments.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
            [0x0, 0x8000, 0xE000, 0x10000]
        );

        std::fs::write(dir.path().join("partitions.bin"), vec![0; 0x1001]).unwrap();
        assert!(load(dir.path())
            .unwrap_err()
            .to_string()
            .contains("partitions.bin"));
        std::fs::write(dir.path().join("partitions.bin"), vec![0; 0x1000]).unwrap();
        std::fs::remove_file(dir.path().join("boot_app0.bin")).unwrap();
        assert!(load(dir.path())
            .unwrap_err()
            .to_string()
            .contains("boot_app0.bin"));
    }

    #[test]
    fn version_line_must_be_a_short_plain_token() {
        assert_eq!(
            firmware_version(b"x version=1.10.0\n").as_deref(),
            Some("1.10.0")
        );
        assert_eq!(
            firmware_version(b"version=unknown\n").as_deref(),
            Some("unknown")
        );
        assert_eq!(firmware_version(b"version=\n"), None);
        assert_eq!(firmware_version(b"version=%s\n"), None);
        assert_eq!(firmware_version(b"version=1.0"), None);
    }
}
