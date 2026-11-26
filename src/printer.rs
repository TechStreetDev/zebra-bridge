//! Raw USB access to a Zebra printer (ZD420/ZD421 and other Link-OS models).
//!
//! ZPL is written to the printer's bulk OUT endpoint, and host queries (`~HS` status, `~HI`
//! identity) are answered on its bulk IN endpoint, each response framed as STX ... ETX.
//! The device is opened per request so unplugging/replugging the printer needs no restart.

use anyhow::{anyhow, bail, Context as _, Result};
use rusb::{Context, Device, DeviceHandle, Direction, TransferType, UsbContext};
use serde::Serialize;
use std::time::{Duration, Instant};

pub const ZEBRA_VENDOR_ID: u16 = 0x0a5f;
const USB_CLASS_PRINTER: u8 = 7;
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const STX: u8 = 0x02;
const ETX: u8 = 0x03;

#[derive(Debug, Clone, Serialize)]
pub struct PrinterInfo {
    /// How the API addresses this printer: its serial number, or its USB position if it has none
    pub id: String,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub bus: u8,
    pub address: u8,
}

/// What `~HI` reports, e.g. "ZD420-203dpi,V84.20.18Z,8,8192KB"
#[derive(Debug, Clone, Serialize)]
pub struct Identity {
    pub model: String,
    pub firmware: String,
    /// Dots per mm: 8 = 203 dpi, 12 = 300 dpi
    pub dpmm: u32,
    pub dpi: u32,
}

/// The flags from `~HS` that decide whether a label can print
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub paper_out: bool,
    pub paused: bool,
    pub head_open: bool,
    pub ribbon_out: bool,
    pub buffer_full: bool,
    pub head_too_cold: bool,
    pub head_too_hot: bool,
    pub formats_in_buffer: u32,
}

impl Status {
    /// Human-readable reasons the printer can't print right now; empty when ready
    pub fn problems(&self) -> Vec<&'static str> {
        let mut problems = Vec::new();
        if self.head_open { problems.push("The print head is open") }
        if self.paper_out { problems.push("The printer is out of labels") }
        if self.ribbon_out { problems.push("The printer is out of ribbon") }
        if self.paused { problems.push("The printer is paused") }
        if self.buffer_full { problems.push("The printer's buffer is full") }
        if self.head_too_cold { problems.push("The print head is too cold") }
        if self.head_too_hot { problems.push("The print head is too hot") }
        problems
    }
}

/// The printer's own print settings, as read over SGD
#[derive(Debug, Clone, Serialize)]
pub struct Settings {
    /// `print.tone`: 0 to 30
    pub darkness: f32,
    /// `media.speed`: inches per second
    pub speed: f32,
    /// `zpl.label_top`: dots the label is moved down (-120 to 120)
    pub label_top: i32,
    /// `zpl.left_position`: dots the label is shifted left
    pub left_position: i32,
}

pub struct Printer {
    handle: DeviceHandle<Context>,
    interface: u8,
    endpoint_out: u8,
    endpoint_in: Option<u8>,
}

struct Endpoints {
    interface: u8,
    setting: u8,
    out: u8,
    input: Option<u8>,
}

fn read_strings(device: &Device<Context>, timeout: Duration) -> (Option<String>, Option<String>) {
    let Ok(descriptor) = device.device_descriptor() else { return (None, None) };
    let Ok(handle) = device.open() else { return (None, None) };
    (
        handle.read_product_string_ascii(&descriptor).ok().or_else(|| {
            let lang = handle.read_languages(timeout).ok()?.into_iter().next()?;
            handle.read_product_string(lang, &descriptor, timeout).ok()
        }),
        handle.read_serial_number_string_ascii(&descriptor).ok(),
    )
}

fn usb_context() -> Result<Context> {
    Context::new().map_err(|e| {
        if cfg!(target_os = "linux") && !std::path::Path::new("/dev/bus/usb").exists() {
            anyhow!("Couldn't start libusb ({e}): /dev/bus/usb doesn't exist. In Docker, run with -v /dev/bus/usb:/dev/bus/usb --device-cgroup-rule='c 189:* rmw'")
        } else {
            anyhow!("Couldn't start libusb: {e}")
        }
    })
}

fn zebra_devices(context: &Context) -> Result<Vec<Device<Context>>> {
    Ok(context
        .devices()
        .context("Couldn't list USB devices")?
        .iter()
        .filter(|d| d.device_descriptor().map(|desc| desc.vendor_id() == ZEBRA_VENDOR_ID).unwrap_or(false))
        .collect())
}

fn describe(device: &Device<Context>) -> PrinterInfo {
    let (product, serial) = read_strings(device, Duration::from_millis(500));
    let (bus, address) = (device.bus_number(), device.address());
    PrinterInfo {
        id: serial.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| format!("usb-{bus}-{address}")),
        product,
        serial,
        bus,
        address,
    }
}

/// Every Zebra printer on USB
pub fn list() -> Result<Vec<PrinterInfo>> {
    let context = usb_context()?;
    Ok(zebra_devices(&context)?.iter().map(describe).collect())
}

/// The printer-class interface with a bulk OUT endpoint (and bulk IN, for status queries)
fn find_endpoints(device: &Device<Context>) -> Result<Endpoints> {
    let config = device.active_config_descriptor().context("Couldn't read the printer's USB configuration")?;
    let mut fallback = None;
    for interface in config.interfaces() {
        for setting in interface.descriptors() {
            let mut out = None;
            let mut input = None;
            for endpoint in setting.endpoint_descriptors() {
                if endpoint.transfer_type() != TransferType::Bulk { continue }
                match endpoint.direction() {
                    Direction::Out => out = out.or(Some(endpoint.address())),
                    Direction::In => input = input.or(Some(endpoint.address())),
                }
            }
            let Some(out) = out else { continue };
            let found = Endpoints { interface: setting.interface_number(), setting: setting.setting_number(), out, input };
            if setting.class_code() == USB_CLASS_PRINTER { return Ok(found) }
            fallback = fallback.or(Some(found));
        }
    }
    fallback.ok_or_else(|| anyhow!("The printer has no bulk USB endpoint to send labels to"))
}

impl Printer {
    /// Opens the Zebra with this id (see `PrinterInfo::id`)
    pub fn open(id: &str) -> Result<Printer> {
        let context = usb_context()?;
        let device = zebra_devices(&context)?
            .into_iter()
            .find(|device| describe(device).id == id)
            .ok_or_else(|| anyhow!("Printer {id} isn't connected. Check it's switched on and plugged in"))?;

        let endpoints = find_endpoints(&device)?;
        let handle = device.open().map_err(|e| match e {
            rusb::Error::NotSupported | rusb::Error::Access if cfg!(windows) => anyhow!(
                "Couldn't open the printer over USB ({e}). On Windows the printer needs the WinUSB driver: install it with Zadig (see README)"
            ),
            rusb::Error::Access => anyhow!("No permission to open the printer over USB ({e}). On Linux, add the udev rule from the README"),
            _ => anyhow!("Couldn't open the printer over USB: {e}"),
        })?;
        // Linux binds the usblp kernel driver to printers; detach it while we use the device.
        // Not supported (or needed) on Windows/macOS.
        let _ = handle.set_auto_detach_kernel_driver(true);
        handle.claim_interface(endpoints.interface).context("Couldn't claim the printer's USB interface; is another program using it?")?;
        if endpoints.setting != 0 {
            handle.set_alternate_setting(endpoints.interface, endpoints.setting).context("Couldn't select the printer's USB interface")?;
        }

        Ok(Printer { handle, interface: endpoints.interface, endpoint_out: endpoints.out, endpoint_in: endpoints.input })
    }

    pub fn write(&self, data: &[u8]) -> Result<()> {
        let mut sent = 0;
        while sent < data.len() {
            let n = self.handle.write_bulk(self.endpoint_out, &data[sent..], WRITE_TIMEOUT).context("Sending to the printer failed")?;
            if n == 0 { bail!("The printer stopped accepting data") }
            sent += n;
        }
        Ok(())
    }

    /// Sends a host query and collects `frames` STX...ETX responses
    fn query(&self, command: &[u8], frames: usize) -> Result<Vec<String>> {
        let endpoint = self.endpoint_in.ok_or_else(|| anyhow!("The printer can't report status over this USB connection"))?;
        let mut buf = [0u8; 1024];

        // Drop any stale response left from an earlier query
        while matches!(self.handle.read_bulk(endpoint, &mut buf, Duration::from_millis(50)), Ok(n) if n > 0) {}

        self.write(command)?;
        let deadline = Instant::now() + QUERY_TIMEOUT;
        let mut response = Vec::new();
        while response.iter().filter(|&&b| b == ETX).count() < frames {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { bail!("The printer didn't answer a status query") }
            match self.handle.read_bulk(endpoint, &mut buf, left) {
                Ok(n) => response.extend_from_slice(&buf[..n]),
                Err(rusb::Error::Timeout) => bail!("The printer didn't answer a status query"),
                Err(e) => return Err(anyhow!("Reading from the printer failed: {e}")),
            }
        }

        Ok(response
            .split(|&b| b == ETX)
            .filter_map(|chunk| {
                let start = chunk.iter().position(|&b| b == STX)?;
                Some(String::from_utf8_lossy(&chunk[start + 1..]).trim().to_string())
            })
            .take(frames)
            .collect())
    }

    /// Reads an SGD setting. Unlike `~` queries, the answer is a bare quoted string ("4.0"), with
    /// "?" for a setting the printer doesn't have.
    fn getvar(&self, name: &str) -> Result<String> {
        let endpoint = self.endpoint_in.ok_or_else(|| anyhow!("The printer can't report settings over this USB connection"))?;
        let mut buf = [0u8; 256];
        while matches!(self.handle.read_bulk(endpoint, &mut buf, Duration::from_millis(50)), Ok(n) if n > 0) {}

        self.write(format!("! U1 getvar \"{name}\"\r\n").as_bytes())?;
        let deadline = Instant::now() + QUERY_TIMEOUT;
        let mut response = Vec::new();
        while response.iter().filter(|&&b| b == b'"').count() < 2 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { bail!("The printer didn't answer a settings query ({name})") }
            match self.handle.read_bulk(endpoint, &mut buf, left) {
                Ok(n) => response.extend_from_slice(&buf[..n]),
                Err(rusb::Error::Timeout) => bail!("The printer didn't answer a settings query ({name})"),
                Err(e) => return Err(anyhow!("Reading from the printer failed: {e}")),
            }
        }
        parse_getvar(&String::from_utf8_lossy(&response)).ok_or_else(|| anyhow!("The printer doesn't have the {name} setting"))
    }

    pub fn settings(&self) -> Result<Settings> {
        let number = |name: &str| -> Result<f32> {
            let value = self.getvar(name)?;
            value.parse().map_err(|_| anyhow!("Unexpected {name} value: {value:?}"))
        };
        Ok(Settings {
            darkness: number("print.tone")?,
            speed: number("media.speed")?,
            label_top: number("zpl.label_top")?.round() as i32,
            left_position: number("zpl.left_position")?.round() as i32,
        })
    }

    pub fn identity(&self) -> Result<Identity> {
        let frames = self.query(b"~HI", 1)?;
        parse_identity(&frames[0]).ok_or_else(|| anyhow!("Unexpected ~HI response: {:?}", frames[0]))
    }

    pub fn status(&self) -> Result<Status> {
        let frames = self.query(b"~HS", 3)?;
        parse_status(&frames).ok_or_else(|| anyhow!("Unexpected ~HS response: {frames:?}"))
    }
}

impl Drop for Printer {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(self.interface);
    }
}

fn parse_identity(frame: &str) -> Option<Identity> {
    let parts: Vec<&str> = frame.split(',').map(str::trim).collect();
    let dpmm: u32 = parts.get(2)?.parse().ok()?;
    Some(Identity {
        model: parts.first()?.to_string(),
        firmware: parts.get(1).unwrap_or(&"").to_string(),
        dpmm,
        // Zebra's nominal resolutions (12 dots/mm is sold as 300 dpi, not 305)
        dpi: match dpmm { 6 => 152, 8 => 203, 12 => 300, 24 => 600, other => (other as f64 * 25.4).round() as u32 },
    })
}

/// The value between the first pair of quotes; None for "?" (no such setting)
fn parse_getvar(response: &str) -> Option<String> {
    let value = response.split('"').nth(1)?.trim();
    (value != "?").then(|| value.to_string())
}

/// `~HS` answers three strings:
/// 1. aaa,b,c,dddd,eee,f,g,h,iii,j,k,l: b paper out, c paused, eee formats in buffer,
///    f buffer full, k under temperature, l over temperature
/// 2. mmm,n,o,p,q,...: o head up, p ribbon out, q thermal transfer mode
/// 3. password and static RAM flags (unused)
fn parse_status(frames: &[String]) -> Option<Status> {
    let one: Vec<&str> = frames.first()?.split(',').map(str::trim).collect();
    let two: Vec<&str> = frames.get(1)?.split(',').map(str::trim).collect();
    let flag = |fields: &[&str], i: usize| fields.get(i).map(|v| *v == "1").unwrap_or(false);
    if one.len() < 6 || two.len() < 5 { return None }

    Some(Status {
        paper_out: flag(&one, 1),
        paused: flag(&one, 2),
        formats_in_buffer: one.get(4).and_then(|v| v.parse().ok()).unwrap_or(0),
        buffer_full: flag(&one, 5),
        head_too_cold: flag(&one, 10),
        head_too_hot: flag(&one, 11),
        head_open: flag(&two, 2),
        // Only matters when printing thermal transfer; direct thermal ZD420s report no ribbon
        ribbon_out: flag(&two, 3) && flag(&two, 4),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_identity() {
        let id = parse_identity("ZD420-203dpi,V84.20.18Z,8,8192KB").unwrap();
        assert_eq!((id.model.as_str(), id.dpmm, id.dpi), ("ZD420-203dpi", 8, 203));
        assert_eq!(parse_identity("ZD421-300dpi,V93.21.15Z,12,8192KB").unwrap().dpi, 300);
    }

    #[test]
    fn parses_getvar() {
        assert_eq!(parse_getvar("\"4.0\"").as_deref(), Some("4.0"));
        assert_eq!(parse_getvar("\"-12\"\r\n").as_deref(), Some("-12"));
        assert_eq!(parse_getvar("\"?\""), None);
    }

    #[test]
    fn parses_status() {
        let ready = vec!["030,0,0,1218,000,0,0,0,000,0,0,0".to_string(), "000,0,0,0,0,2,4,0,00000000,1,000".to_string(), "1234,0".to_string()];
        assert!(parse_status(&ready).unwrap().problems().is_empty());

        let broken = vec!["030,1,1,1218,000,0,0,0,000,0,0,0".to_string(), "000,0,1,0,0,2,4,0,00000000,1,000".to_string(), "1234,0".to_string()];
        let status = parse_status(&broken).unwrap();
        assert!(status.paper_out && status.paused && status.head_open && !status.ribbon_out);
        assert_eq!(status.problems().len(), 3);
    }
}
