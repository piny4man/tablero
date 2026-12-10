//! External screens' brightness over DDC/CI.
//!
//! Desktop screens have no `/sys/class/backlight` device, but most accept
//! brightness changes over the video cable: DDC/CI, the VESA MCCS "VCP 0x10"
//! feature, carried on the GPU's I2C buses (`/dev/i2c-N`, from the `i2c-dev`
//! module). This module speaks that protocol directly — a get and a set
//! packet with an XOR checksum — so no external tool or crate is needed.
//!
//! A worker thread finds the screens (a bus with an EDID at `0x50` that
//! answers VCP 0x10 at `0x37`), reads their brightness every few seconds,
//! looks again when the connected screens change, and applies scroll steps.
//! Steps that arrive while it is busy are added up and sent as one change,
//! because each DDC/CI transaction takes tens of milliseconds.
//!
//! Access needs read-write permission on the bus device. The `ddcutil`
//! package's udev rule grants that to the logged-in user for video buses
//! only, which also keeps this away from SMBus and other system buses.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use log::{debug, warn};

use crate::backlight::adjusted_brightness;
use crate::command::CommandReceiver;
use crate::producer::{MsgSender, Producer, ProducerFuture, ProducerResult};
use crate::widget::{Backlight, Command, Msg, ScrollDirection};

/// I2C address of a screen's DDC/CI interface.
const DDC_ADDRESS: u16 = 0x37;
/// I2C address of a screen's EDID.
const EDID_ADDRESS: u16 = 0x50;
/// Host source address byte that starts every request.
const HOST: u8 = 0x51;
/// Destination address used in the request checksum (0x37 << 1).
const DISPLAY_WRITE: u8 = 0x6E;
/// Virtual host address used in the reply checksum.
const HOST_READ: u8 = 0x50;
/// MCCS VCP code for brightness.
pub const BRIGHTNESS: u8 = 0x10;
/// Bytes in a "VCP feature reply".
const REPLY_LEN: usize = 11;
/// A screen that is busy answers with this "null message" length byte.
const NULL_LENGTH: u8 = 0x80;
/// Attempts for one read before the screen is treated as not answering.
const ATTEMPTS: usize = 3;
/// How often the worker re-reads brightness changed from a screen's own menu.
const POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Failed reads in a row before a screen is treated as gone.
const MAX_MISSES: u8 = 3;
/// Poll rounds between scans while fewer screens answer than are connected.
const RESCAN_ROUNDS: u32 = 6;
/// Prefix that marks an external screen's [`Backlight::name`].
pub const NAME_PREFIX: &str = "ddc:";

/// One I2C bus, as the protocol needs it. Implemented over `/dev/i2c-N` by
/// [`I2cDev`] and by fakes in tests.
pub trait I2cBus {
    /// Address the next reads and writes to the 7-bit I2C `address`.
    fn set_address(&mut self, address: u16) -> io::Result<()>;
    /// Send `data` as one I2C write.
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    /// Fill `buf` with one I2C read.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<()>;
}

/// Waits the MCCS spec asks for between a request and what follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// After a get request, before reading the reply (spec: 40 ms).
    pub reply: Duration,
    /// After a set request, before the next request (spec: 50 ms).
    pub write: Duration,
}

impl Timing {
    /// The delays from the DDC/CI specification.
    pub const SPEC: Self = Self {
        reply: Duration::from_millis(40),
        write: Duration::from_millis(50),
    };
    /// No waiting, for fakes.
    pub const NONE: Self = Self {
        reply: Duration::ZERO,
        write: Duration::ZERO,
    };
}

fn checksum(seed: u8, bytes: &[u8]) -> u8 {
    bytes.iter().fold(seed, |sum, byte| sum ^ byte)
}

/// The "get VCP feature" request for `vcp`, checksum included.
pub fn get_vcp_request(vcp: u8) -> [u8; 5] {
    let mut packet = [HOST, 0x82, 0x01, vcp, 0];
    packet[4] = checksum(DISPLAY_WRITE, &packet[..4]);
    packet
}

/// The "set VCP feature" request that sets `vcp` to `value`, checksum included.
pub fn set_vcp_request(vcp: u8, value: u16) -> [u8; 7] {
    let [high, low] = value.to_be_bytes();
    let mut packet = [HOST, 0x84, 0x03, vcp, high, low, 0];
    packet[6] = checksum(DISPLAY_WRITE, &packet[..6]);
    packet
}

/// The current and maximum value from a "VCP feature reply" for `vcp`.
pub fn parse_vcp_reply(reply: &[u8], vcp: u8) -> io::Result<(u16, u16)> {
    let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    if reply.len() >= 2 && reply[1] == NULL_LENGTH {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, "screen is busy"));
    }
    if reply.len() < REPLY_LEN {
        return Err(invalid("short reply"));
    }
    let reply = &reply[..REPLY_LEN];
    if reply[0] != DISPLAY_WRITE || reply[1] != 0x88 || reply[2] != 0x02 {
        return Err(invalid("not a VCP feature reply"));
    }
    if checksum(HOST_READ, &reply[..REPLY_LEN - 1]) != reply[REPLY_LEN - 1] {
        return Err(invalid("bad checksum"));
    }
    if reply[3] != 0 {
        return Err(invalid("feature not supported"));
    }
    if reply[4] != vcp {
        return Err(invalid("reply for another feature"));
    }
    let maximum = u16::from_be_bytes([reply[6], reply[7]]);
    let current = u16::from_be_bytes([reply[8], reply[9]]);
    Ok((current, maximum))
}

/// Read the current and maximum brightness, retrying a busy or garbled reply.
pub fn read_brightness(bus: &mut impl I2cBus, timing: Timing) -> io::Result<(u16, u16)> {
    bus.set_address(DDC_ADDRESS)?;
    let mut last = io::Error::other("no attempt");
    for _ in 0..ATTEMPTS {
        bus.write(&get_vcp_request(BRIGHTNESS))?;
        thread::sleep(timing.reply);
        let mut reply = [0; REPLY_LEN];
        bus.read(&mut reply)?;
        match parse_vcp_reply(&reply, BRIGHTNESS) {
            Ok((_, 0)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "maximum is zero",
                ));
            }
            Ok(values) => return Ok(values),
            Err(error) => last = error,
        }
        thread::sleep(timing.write);
    }
    Err(last)
}

/// Set the brightness to `value`.
pub fn write_brightness(bus: &mut impl I2cBus, value: u16, timing: Timing) -> io::Result<()> {
    bus.set_address(DDC_ADDRESS)?;
    bus.write(&set_vcp_request(BRIGHTNESS, value))?;
    thread::sleep(timing.write);
    Ok(())
}

/// The screen's 128-byte base EDID block.
pub fn read_edid(bus: &mut impl I2cBus) -> io::Result<[u8; 128]> {
    bus.set_address(EDID_ADDRESS)?;
    bus.write(&[0])?;
    let mut edid = [0; 128];
    bus.read(&mut edid)?;
    if edid[..8] != [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00] {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no EDID header"));
    }
    Ok(edid)
}

/// The monitor name stored in an EDID display descriptor, when it has one.
pub fn edid_model(edid: &[u8; 128]) -> Option<String> {
    edid[54..126].chunks(18).find_map(|descriptor| {
        if descriptor[..5] != [0, 0, 0, 0xFC, 0] {
            return None;
        }
        let text = &descriptor[5..];
        let end = text.iter().position(|&b| b == 0x0A).unwrap_or(text.len());
        let name = String::from_utf8_lossy(&text[..end]).trim().to_string();
        (!name.is_empty()).then_some(name)
    })
}

/// I2C bus numbers that may carry a screen: every `i2c-dev` adapter except
/// SMBus controllers, sorted. `sysfs` is normally `/sys`.
pub fn candidate_buses(sysfs: &Path) -> Vec<u32> {
    let Ok(entries) = fs::read_dir(sysfs.join("class/i2c-dev")) else {
        return Vec::new();
    };
    let mut buses: Vec<u32> = entries
        .flatten()
        .filter_map(|entry| {
            let number = entry
                .file_name()
                .to_str()?
                .strip_prefix("i2c-")?
                .parse()
                .ok()?;
            let name = fs::read_to_string(entry.path().join("name")).unwrap_or_default();
            (!name.contains("SMBus")).then_some(number)
        })
        .collect();
    buses.sort_unstable();
    buses
}

/// The connected DRM connectors, so the worker can tell when to look again.
pub fn connected_screens(sysfs: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(sysfs.join("class/drm")) else {
        return Vec::new();
    };
    let mut connected: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            fs::read_to_string(entry.path().join("status"))
                .is_ok_and(|status| status.trim() == "connected")
        })
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect();
    connected.sort();
    connected
}

/// How many of the connected DRM connectors are external screens, the ones
/// DDC/CI can reach. Built-in panels (eDP, LVDS, DSI) are left out.
pub fn external_screens(connected: &[String]) -> usize {
    connected
        .iter()
        .filter(|name| {
            let kind = name.split_once('-').map_or(name.as_str(), |(_, kind)| kind);
            !["eDP", "LVDS", "DSI"]
                .iter()
                .any(|panel| kind.starts_with(panel))
        })
        .count()
}

/// A screen found on a bus.
struct Screen<B> {
    bus: B,
    number: u32,
    model: Option<String>,
    current: u16,
    maximum: u16,
    /// Failed reads since the last good one.
    misses: u8,
}

impl<B> Screen<B> {
    fn snapshot(&self) -> Backlight {
        Backlight::external(
            format!("{NAME_PREFIX}i2c-{}", self.number),
            self.model.clone(),
            u32::from(self.current),
            u32::from(self.maximum),
        )
    }
}

/// Open every candidate bus and keep the ones with a screen that answers.
/// A screen reachable on two buses (its I2C and its DisplayPort AUX bus)
/// shows the same EDID on both and is kept once.
fn scan<B: I2cBus>(
    buses: &[u32],
    open: &mut impl FnMut(u32) -> io::Result<B>,
    timing: Timing,
) -> Vec<Screen<B>> {
    let mut seen = HashSet::new();
    let mut screens = Vec::new();
    for &number in buses {
        let Ok(mut bus) = open(number) else {
            continue;
        };
        let Ok(edid) = read_edid(&mut bus) else {
            continue;
        };
        if seen.contains(&edid) {
            continue;
        }
        match read_brightness(&mut bus, timing) {
            Ok((current, maximum)) => {
                seen.insert(edid);
                let model = edid_model(&edid);
                debug!("ddc: i2c-{number} {model:?} at {current}/{maximum}");
                screens.push(Screen {
                    bus,
                    number,
                    model,
                    current,
                    maximum,
                    misses: 0,
                });
            }
            Err(error) => debug!("ddc: i2c-{number} has an EDID but no brightness: {error}"),
        }
    }
    screens
}

/// One scroll step for every external screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Adjust {
    /// Brighter or darker.
    pub direction: ScrollDirection,
    /// Percentage points of each screen's maximum.
    pub step: f64,
}

impl Adjust {
    fn signed(self) -> f64 {
        match self.direction {
            ScrollDirection::Increase => self.step,
            ScrollDirection::Decrease => -self.step,
        }
    }
}

/// Add up `first` and every step already waiting, so a fast scroll is sent
/// as one change. `None` when they cancel out.
pub fn coalesce(first: Adjust, waiting: impl IntoIterator<Item = Adjust>) -> Option<Adjust> {
    let net = waiting
        .into_iter()
        .fold(first.signed(), |net, adjust| net + adjust.signed());
    if net.abs() < f64::EPSILON {
        return None;
    }
    Some(Adjust {
        direction: if net > 0.0 {
            ScrollDirection::Increase
        } else {
            ScrollDirection::Decrease
        },
        step: net.abs(),
    })
}

/// Where the worker finds screens and how it talks to them.
pub struct Worker<B, O> {
    /// The sysfs root, normally `/sys`.
    pub sysfs: PathBuf,
    /// Opens `/dev/i2c-N` for a bus number.
    pub open: O,
    /// Protocol delays.
    pub timing: Timing,
    /// How long to wait for a step before re-reading every screen.
    pub poll: Duration,
    #[doc(hidden)]
    pub _bus: std::marker::PhantomData<B>,
}

impl<B: I2cBus, O: FnMut(u32) -> io::Result<B>> Worker<B, O> {
    /// Run until `publish` reports the bar is gone. `publish` gets every
    /// screen whenever a value changes; `requests` brings scroll steps and,
    /// once closed, leaves the worker polling only.
    pub fn run(
        mut self,
        requests: Receiver<Adjust>,
        mut publish: impl FnMut(Vec<Backlight>) -> bool,
    ) {
        let mut connected = connected_screens(&self.sysfs);
        let mut screens = scan(&candidate_buses(&self.sysfs), &mut self.open, self.timing);
        let mut sent = snapshot(&screens);
        if !publish(sent.clone()) {
            return;
        }
        let mut requests = Some(requests);
        let mut rounds = 0;
        loop {
            let request = match &requests {
                Some(rx) => match rx.recv_timeout(self.poll) {
                    Ok(first) => coalesce(first, rx.try_iter()).map(Some),
                    Err(RecvTimeoutError::Timeout) => Some(None),
                    Err(RecvTimeoutError::Disconnected) => {
                        requests = None;
                        Some(None)
                    }
                },
                None => {
                    thread::sleep(self.poll);
                    Some(None)
                }
            };
            match request {
                // Steps that cancelled out.
                None => continue,
                Some(Some(adjust)) => self.adjust(&mut screens, adjust),
                Some(None) => {
                    let now = connected_screens(&self.sysfs);
                    rounds += 1;
                    // A screen still waking up, or dropped after missed
                    // reads, is looked for again without a connector change.
                    let short = screens.len() < external_screens(&now);
                    if now != connected || (short && rounds >= RESCAN_ROUNDS) {
                        connected = now;
                        rounds = 0;
                        screens = scan(&candidate_buses(&self.sysfs), &mut self.open, self.timing);
                    } else {
                        self.refresh(&mut screens);
                    }
                }
            }
            let next = snapshot(&screens);
            if next != sent {
                sent = next;
                if !publish(sent.clone()) {
                    return;
                }
            }
        }
    }

    fn adjust(&self, screens: &mut [Screen<B>], adjust: Adjust) {
        for screen in screens {
            let next = adjusted_brightness(
                u32::from(screen.current),
                u32::from(screen.maximum),
                adjust.direction,
                adjust.step,
            ) as u16;
            if next == screen.current {
                continue;
            }
            match write_brightness(&mut screen.bus, next, self.timing) {
                // Screens are slow to report a new value, so trust the write.
                Ok(()) => screen.current = next,
                Err(error) => warn!("ddc: setting i2c-{} failed: {error}", screen.number),
            }
        }
    }

    /// Re-read every screen. A failed read keeps the last value: another
    /// program (ddcutil) may hold the bus for a moment. Only a screen that
    /// misses [`MAX_MISSES`] reads in a row is dropped.
    fn refresh(&self, screens: &mut Vec<Screen<B>>) {
        screens.retain_mut(
            |screen| match read_brightness(&mut screen.bus, self.timing) {
                Ok((current, maximum)) => {
                    screen.current = current;
                    screen.maximum = maximum;
                    screen.misses = 0;
                    true
                }
                Err(error) => {
                    screen.misses += 1;
                    debug!(
                        "ddc: i2c-{} missed a read ({}/{MAX_MISSES}): {error}",
                        screen.number, screen.misses
                    );
                    screen.misses < MAX_MISSES
                }
            },
        );
    }
}

fn snapshot<B>(screens: &[Screen<B>]) -> Vec<Backlight> {
    screens.iter().map(Screen::snapshot).collect()
}

nix::ioctl_write_int_bad!(i2c_set_slave, 0x0703);

/// A `/dev/i2c-N` character device.
pub struct I2cDev(File);

impl I2cDev {
    /// Open bus `number` for reading and writing.
    pub fn open(number: u32) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/i2c-{number}"))
            .map(Self)
    }
}

impl I2cBus for I2cDev {
    // The crate's one `unsafe`: no safe wrapper exists for the I2C_SLAVE
    // ioctl, and every other way to address a device goes through an ioctl too.
    #[allow(unsafe_code)]
    fn set_address(&mut self, address: u16) -> io::Result<()> {
        // SAFETY: I2C_SLAVE takes the address as a plain integer argument, no
        // pointer, on an open descriptor this value owns.
        unsafe { i2c_set_slave(self.0.as_raw_fd(), nix::libc::c_int::from(address)) }
            .map(drop)
            .map_err(io::Error::from)
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.0.write_all(data)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact(buf)
    }
}

/// Produces [`Msg::ExternalBacklight`] from the DDC/CI worker thread.
pub struct DdcProducer {
    requests: Receiver<Adjust>,
}

impl DdcProducer {
    /// A producer that applies the steps arriving on `requests`, which
    /// [`run_commands`] feeds.
    pub fn new(requests: Receiver<Adjust>) -> Self {
        Self { requests }
    }
}

impl Producer for DdcProducer {
    fn name(&self) -> String {
        "ddc".to_string()
    }

    fn run(self: Box<Self>, tx: MsgSender) -> ProducerFuture {
        let requests = self.requests;
        Box::pin(async move {
            let (done, finished) = tokio::sync::oneshot::channel();
            // Blocking I2C work stays on its own thread, detached so a slow
            // screen never holds up shutdown.
            thread::Builder::new()
                .name("tablero-ddc".to_string())
                .spawn(move || {
                    let worker = Worker {
                        sysfs: PathBuf::from("/sys"),
                        open: I2cDev::open,
                        timing: Timing::SPEC,
                        poll: POLL_INTERVAL,
                        _bus: std::marker::PhantomData,
                    };
                    worker.run(requests, |screens| {
                        tx.send(Msg::ExternalBacklight(screens)).is_ok()
                    });
                    let _ = done.send(());
                })?;
            let _ = finished.await;
            ProducerResult::Ok(())
        })
    }
}

/// Hand one step to the DDC/CI worker, for `tablero brightness`. `requests`
/// is `None` when the bar runs without external screen control.
pub fn send_step(requests: Option<&Sender<Adjust>>, adjust: Adjust) -> Result<(), String> {
    let requests = requests.ok_or(
        "external screen brightness is not enabled (needs the backlight widget with ddc on)",
    )?;
    requests
        .send(adjust)
        .map_err(|_| "the external screen worker has stopped".to_string())
}

/// Forward backlight scroll steps to the DDC/CI worker. Every step moves
/// every external screen, whichever screen the widget shows.
pub async fn run_commands(
    mut commands: CommandReceiver,
    requests: Sender<Adjust>,
) -> ProducerResult {
    while let Some(command) = commands.recv().await {
        if let Command::AdjustBacklight {
            direction, step, ..
        } = command
            && requests.send(Adjust { direction, step }).is_err()
        {
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, mpsc};

    /// A screen on a fake bus: answers EDID reads and VCP 0x10 like a monitor.
    #[derive(Debug)]
    struct Monitor {
        edid: [u8; 128],
        current: u16,
        maximum: u16,
        /// Replies that come back busy before a real one.
        busy: usize,
        /// Every brightness read fails, as when another program holds the bus.
        failing: bool,
        writes: Vec<Vec<u8>>,
    }

    fn edid(name: &str, serial: u8) -> [u8; 128] {
        let mut edid = [0; 128];
        edid[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        edid[12] = serial;
        let descriptor = &mut edid[72..90];
        descriptor[..5].copy_from_slice(&[0, 0, 0, 0xFC, 0]);
        let mut text = [0x20; 13];
        text[..name.len()].copy_from_slice(name.as_bytes());
        if name.len() < 13 {
            text[name.len()] = 0x0A;
        }
        descriptor[5..].copy_from_slice(&text);
        edid
    }

    fn monitor(name: &str, serial: u8, current: u16, maximum: u16) -> Arc<Mutex<Monitor>> {
        Arc::new(Mutex::new(Monitor {
            edid: edid(name, serial),
            current,
            maximum,
            busy: 0,
            failing: false,
            writes: Vec::new(),
        }))
    }

    fn reply(current: u16, maximum: u16) -> [u8; 11] {
        let [mh, ml] = maximum.to_be_bytes();
        let [ch, cl] = current.to_be_bytes();
        let mut reply = [0x6E, 0x88, 0x02, 0x00, BRIGHTNESS, 0x00, mh, ml, ch, cl, 0];
        reply[10] = checksum(HOST_READ, &reply[..10]);
        reply
    }

    struct FakeBus {
        monitor: Arc<Mutex<Monitor>>,
        address: u16,
    }

    impl I2cBus for FakeBus {
        fn set_address(&mut self, address: u16) -> io::Result<()> {
            self.address = address;
            Ok(())
        }

        fn write(&mut self, data: &[u8]) -> io::Result<()> {
            let mut monitor = self.monitor.lock().unwrap();
            if self.address == DDC_ADDRESS && data.len() == 7 && data[1] == 0x84 {
                monitor.current = u16::from_be_bytes([data[4], data[5]]);
            }
            monitor.writes.push(data.to_vec());
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8]) -> io::Result<()> {
            let mut monitor = self.monitor.lock().unwrap();
            match self.address {
                EDID_ADDRESS => buf.copy_from_slice(&monitor.edid[..buf.len()]),
                DDC_ADDRESS if monitor.failing => return Err(io::Error::other("bus collision")),
                DDC_ADDRESS if monitor.busy > 0 => {
                    monitor.busy -= 1;
                    buf.fill(0);
                    buf[..3].copy_from_slice(&[0x6E, NULL_LENGTH, 0xBE]);
                }
                DDC_ADDRESS => buf.copy_from_slice(&reply(monitor.current, monitor.maximum)),
                _ => return Err(io::Error::other("nothing at this address")),
            }
            Ok(())
        }
    }

    /// Buses 18 and 9 reach the same screen (AUX and I2C); 19 is a second one.
    fn sysfs() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (bus, name) in [
            (9, "AMDGPU DM i2c hw bus 3"),
            (18, "AMDGPU DM aux hw bus 3"),
            (19, "AMDGPU DM aux hw bus 4"),
            (24, "SMBus PIIX4 adapter port 0 at 0b00"),
        ] {
            let dir = root.path().join(format!("class/i2c-dev/i2c-{bus}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("name"), format!("{name}\n")).unwrap();
        }
        for (connector, status) in [("card1-DP-1", "connected"), ("card1-eDP-1", "disconnected")] {
            let dir = root.path().join(format!("class/drm/{connector}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("status"), format!("{status}\n")).unwrap();
        }
        root
    }

    #[test]
    fn requests_match_the_mccs_packets_ddcutil_sends() {
        assert_eq!(get_vcp_request(0x10), [0x51, 0x82, 0x01, 0x10, 0xAC]);
        assert_eq!(
            set_vcp_request(0x10, 50),
            [0x51, 0x84, 0x03, 0x10, 0x00, 0x32, 0x9A]
        );
    }

    #[test]
    fn replies_give_current_and_maximum_and_reject_garbage() {
        assert_eq!(
            parse_vcp_reply(&reply(25, 100), BRIGHTNESS).unwrap(),
            (25, 100)
        );
        let mut bad = reply(25, 100);
        bad[10] ^= 1;
        assert!(parse_vcp_reply(&bad, BRIGHTNESS).is_err());
        let mut unsupported = reply(25, 100);
        unsupported[3] = 1;
        unsupported[10] = checksum(HOST_READ, &unsupported[..10]);
        assert!(parse_vcp_reply(&unsupported, BRIGHTNESS).is_err());
        assert!(parse_vcp_reply(&reply(25, 100), 0x12).is_err());
        assert_eq!(
            parse_vcp_reply(&[0x6E, NULL_LENGTH, 0xBE], BRIGHTNESS)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn a_busy_screen_is_asked_again() {
        let screen = monitor("MSI", 1, 40, 100);
        screen.lock().unwrap().busy = 2;
        let mut bus = FakeBus {
            monitor: screen,
            address: 0,
        };
        assert_eq!(read_brightness(&mut bus, Timing::NONE).unwrap(), (40, 100));
    }

    #[test]
    fn edid_gives_the_monitor_name() {
        assert_eq!(
            edid_model(&edid("DELL U2723QE", 1)).as_deref(),
            Some("DELL U2723QE")
        );
        assert_eq!(edid_model(&[0; 128]), None);
    }

    #[test]
    fn smbus_adapters_are_never_candidates() {
        let root = sysfs();
        assert_eq!(candidate_buses(root.path()), vec![9, 18, 19]);
        assert_eq!(
            connected_screens(root.path()),
            vec!["card1-DP-1".to_string()]
        );
    }

    #[test]
    fn steps_add_up_and_cancel_out() {
        let up = Adjust {
            direction: ScrollDirection::Increase,
            step: 5.0,
        };
        let down = Adjust {
            direction: ScrollDirection::Decrease,
            step: 5.0,
        };
        assert_eq!(
            coalesce(up, [up, up]),
            Some(Adjust {
                direction: ScrollDirection::Increase,
                step: 15.0
            })
        );
        assert_eq!(coalesce(up, [down]), None);
        assert_eq!(
            coalesce(down, [down, up]),
            Some(Adjust {
                direction: ScrollDirection::Decrease,
                step: 5.0
            })
        );
    }

    fn fake_worker(
        buses: Vec<(u32, Arc<Mutex<Monitor>>)>,
    ) -> Worker<FakeBus, impl FnMut(u32) -> io::Result<FakeBus>> {
        Worker {
            sysfs: PathBuf::new(),
            open: move |number| {
                buses
                    .iter()
                    .find(|(bus, _)| *bus == number)
                    .map(|(_, monitor)| FakeBus {
                        monitor: monitor.clone(),
                        address: 0,
                    })
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            },
            timing: Timing::NONE,
            poll: Duration::from_secs(60),
            _bus: std::marker::PhantomData,
        }
    }

    #[test]
    fn a_screen_that_misses_a_read_keeps_its_last_value() {
        let msi = monitor("MSI MAG", 1, 25, 100);
        let mut worker = fake_worker(vec![(9, msi.clone())]);
        let mut screens = scan(&[9], &mut worker.open, worker.timing);
        assert_eq!(screens.len(), 1);

        // brightness.sh's ddcutil holds the bus: the read fails, the screen stays.
        msi.lock().unwrap().failing = true;
        worker.refresh(&mut screens);
        assert_eq!(
            snapshot(&screens)
                .iter()
                .map(Backlight::percent)
                .collect::<Vec<_>>(),
            vec![25]
        );

        // The next good read picks up what changed meanwhile.
        let mut monitor = msi.lock().unwrap();
        monitor.failing = false;
        monitor.current = 70;
        drop(monitor);
        worker.refresh(&mut screens);
        assert_eq!(
            snapshot(&screens)
                .iter()
                .map(Backlight::percent)
                .collect::<Vec<_>>(),
            vec![70]
        );
    }

    #[test]
    fn a_screen_that_keeps_missing_reads_is_dropped() {
        let msi = monitor("MSI MAG", 1, 25, 100);
        let mut worker = fake_worker(vec![(9, msi.clone())]);
        let mut screens = scan(&[9], &mut worker.open, worker.timing);
        msi.lock().unwrap().failing = true;
        for _ in 1..MAX_MISSES {
            worker.refresh(&mut screens);
            assert_eq!(screens.len(), 1);
        }
        worker.refresh(&mut screens);
        assert!(screens.is_empty());
    }

    #[test]
    fn a_step_reaches_the_worker_or_says_why_not() {
        let up = Adjust {
            direction: ScrollDirection::Increase,
            step: 5.0,
        };
        assert!(send_step(None, up).unwrap_err().contains("not enabled"));

        let (requests, steps) = mpsc::channel();
        send_step(Some(&requests), up).unwrap();
        assert_eq!(steps.try_recv().unwrap(), up);

        drop(steps);
        assert!(
            send_step(Some(&requests), up)
                .unwrap_err()
                .contains("stopped")
        );
    }

    #[test]
    fn worker_finds_each_screen_once_and_steps_them_together() {
        let root = sysfs();
        let msi = monitor("MSI MAG", 1, 25, 100);
        let dell = monitor("DELL U2723QE", 2, 50, 100);
        let buses = [(9, msi.clone()), (18, msi.clone()), (19, dell.clone())];
        let worker = Worker {
            sysfs: root.path().to_path_buf(),
            open: move |number| {
                buses
                    .iter()
                    .find(|(bus, _)| *bus == number)
                    .map(|(_, monitor)| FakeBus {
                        monitor: monitor.clone(),
                        address: 0,
                    })
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            },
            timing: Timing::NONE,
            poll: Duration::from_secs(60),
            _bus: std::marker::PhantomData,
        };
        let (requests, rx) = mpsc::channel();
        let (seen, published) = mpsc::channel();
        let handle = thread::spawn(move || {
            worker.run(rx, move |screens| seen.send(screens).is_ok());
        });

        let first = published.recv_timeout(Duration::from_secs(5)).unwrap();
        let names: Vec<_> = first
            .iter()
            .map(|s| (s.name().to_string(), s.label().to_string(), s.percent()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("ddc:i2c-9".to_string(), "MSI MAG".to_string(), 25),
                ("ddc:i2c-19".to_string(), "DELL U2723QE".to_string(), 50),
            ]
        );

        requests
            .send(Adjust {
                direction: ScrollDirection::Increase,
                step: 5.0,
            })
            .unwrap();
        let second = published.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            second.iter().map(Backlight::percent).collect::<Vec<_>>(),
            vec![30, 55]
        );
        assert_eq!(msi.lock().unwrap().current, 30);
        assert_eq!(dell.lock().unwrap().current, 55);

        // A change the worker can only send to a closed bar: closing the
        // requests makes it re-read at once, and the failed publish ends it.
        dell.lock().unwrap().current = 10;
        drop(published);
        drop(requests);
        handle.join().unwrap();
    }

    #[test]
    fn only_external_connectors_count_as_ddc_screens() {
        let connected =
            ["card1-DP-1", "card1-DP-2", "card1-eDP-1", "card0-HDMI-A-1"].map(String::from);
        assert_eq!(external_screens(&connected), 3);
    }

    /// A screen that missed the first scan (still waking up, or its bus
    /// busy) is found again without a connector change.
    #[test]
    fn a_screen_missing_from_the_scan_is_found_later() {
        let root = tempfile::tempdir().unwrap();
        for bus in [9, 10] {
            let dir = root.path().join(format!("class/i2c-dev/i2c-{bus}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("name"), "AMDGPU DM i2c hw bus\n").unwrap();
        }
        for connector in ["card1-DP-1", "card1-DP-2"] {
            let dir = root.path().join(format!("class/drm/{connector}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("status"), "connected\n").unwrap();
        }
        let big = monitor("DELL U2724D", 1, 70, 100);
        let small = monitor("DELL U2424H", 2, 70, 100);
        small.lock().unwrap().failing = true;
        let mut worker = fake_worker(vec![(9, big.clone()), (10, small.clone())]);
        worker.sysfs = root.path().to_path_buf();
        worker.poll = Duration::from_millis(5);

        let (_requests, rx) = mpsc::channel();
        let (seen, published) = mpsc::channel();
        let handle = thread::spawn(move || {
            worker.run(rx, move |screens| seen.send(screens).is_ok());
        });
        let names = |screens: Vec<Backlight>| -> Vec<String> {
            screens.iter().map(|s| s.label().to_string()).collect()
        };
        let first = published.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(names(first), vec!["DELL U2724D"]);

        small.lock().unwrap().failing = false;
        let second = published.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(names(second), vec!["DELL U2724D", "DELL U2424H"]);

        // A change sent to a closed bar ends the worker.
        drop(published);
        big.lock().unwrap().current = 10;
        handle.join().unwrap();
    }

    /// Read-only check against the real screens: scans, prints, never writes.
    /// Run with `cargo test -p tablero --lib ddc::tests::real -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs DDC/CI screens and i2c-dev access"]
    fn real_screens_answer_brightness_reads() {
        let buses = candidate_buses(Path::new("/sys"));
        let screens = scan(&buses, &mut I2cDev::open, Timing::SPEC);
        for screen in &screens {
            println!(
                "i2c-{} {:?} {}/{}",
                screen.number, screen.model, screen.current, screen.maximum
            );
        }
        assert!(
            !screens.is_empty(),
            "no DDC/CI screen answered on {buses:?}"
        );
    }
}
