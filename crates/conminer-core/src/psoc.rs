//! PSoC TAC ("Alpaca") board control, natively.
//!
//! Some Qualcomm TAC debug boards carry a PSoC instead of an FTDI GPIO
//! channel: the board's straps, power key and battery switch hang off a
//! microcontroller that enumerates as a Qualcomm "Embedded Power
//! Measurement (EPM)" device (05c6:9302) and takes text commands on its CDC
//! ACM interface. The board's UARTs are a separate FT4232H on the same
//! harness hub.
//!
//! The protocol is the vendor pytac's `PsocPort`: a carriage return wakes a
//! `CMD >> ` prompt, `pin <value> <number>` sets one line, and the firmware
//! answers `ok` (or `Command not recognized.`). There is no command that
//! reads a pin back, so the `ok` is the only acknowledgement there is, and a
//! missing one stops the sequence. `getboardid` names the board's config
//! (`TAC_PSOC_<id>.tcnf`), and nothing is driven unless it names one whose
//! pin map is transcribed here.
//!
//! Pin values are written as the vendor script states them: pytac's
//! `PsocPin.set` ignores the config's `inverted` flag, so `battery 1` is
//! `pin 1 53` and cuts the battery.

use crate::error::{ErrorCode, Result, ToolError};
use crate::tac::{Action, PinSink, Step};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// `TAC_PSOC_82.tcnf` ("SHIKRA PSOC"), the config the Eliza EVK's PSoC
/// reports with `getboardid`.
pub const SHIKRA_BOARD_ID: u32 = 82;

/// One PSoC board type: its id and the pins its script drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsocProfile {
    pub board_id: u32,
    pub name: &'static str,
    /// Command name -> PSoC pin number. Only enabled pins.
    pub pins: BTreeMap<&'static str, u8>,
}

impl PsocProfile {
    /// `TAC_PSOC_82.tcnf`, transcribed: its enabled pins. `usb1` (36) and
    /// `eud` (15) are disabled in the config and pytac skips them, so they
    /// are not here.
    pub fn shikra() -> PsocProfile {
        PsocProfile {
            board_id: SHIKRA_BOARD_ID,
            name: "SHIKRA PSOC",
            pins: BTreeMap::from([
                ("volup", 34),
                ("pshold", 37),
                ("sdcard", 47),
                ("pkey", 50),
                ("voldn", 51),
                ("battery", 53),
                ("pedl", 54),
                ("usb0", 55),
            ]),
        }
    }

    /// The profile for a board id, if its pin map is known.
    pub fn for_board_id(id: u32) -> Option<PsocProfile> {
        (id == SHIKRA_BOARD_ID).then(PsocProfile::shikra)
    }

    pub fn pin(&self, name: &str) -> Option<u8> {
        self.pins.get(name).copied()
    }
}

/// The vendor's `script` block for `TAC_PSOC_82`, natively.
///
/// ```text
/// def powerOffTheDevice() battery 1; usb0 1; usb1 1
/// def powerOnTheDevice()  delay 500; battery 0; delay 900; usb0 0; usb1 0;
///                         delay 30
/// def powerOff()  powerOffTheDevice; pkey 0; volup 0; voldn 0; pedl 0
/// def powerOn()   powerOff; powerOnTheDevice; pkey 1; delay 800; pkey 0
/// def bootToEDL() powerOffTheDevice; pkey 0; volup 0; voldn 0; pedl 1;
///                 powerOnTheDevice; pkey 1; delay $edl (1300); pkey 0;
///                 pedl 0
/// ```
///
/// `usb1` is disabled in the config and skipped, as pytac skips it.
/// `settle_ms` is added to the 500 ms before the battery is restored, so a
/// cycle holds the board off for the controller's `off_settle_s`.
///
/// EDL releases `pedl` itself once the power key is let go: the strap is
/// sampled during the press, so the board is in EDL when this returns and
/// nothing is held across the next boot. UEFI and FASTBOOT exist in the
/// vendor script but are not offered until they are measured on a board.
pub fn sequence(profile: &PsocProfile, action: Action, settle_ms: u64) -> Result<Vec<Step>> {
    for name in ["battery", "usb0", "pkey", "volup", "voldn", "pedl"] {
        if profile.pin(name).is_none() {
            return Err(ToolError::new(
                ErrorCode::HookNotConfigured,
                format!("this PSoC board ({}) has no {name:?} pin", profile.name),
            ));
        }
    }
    let off = || vec![Step::Set("battery", true), Step::Set("usb0", true)];
    let buttons = |pedl: bool| {
        vec![
            Step::Set("pkey", false),
            Step::Set("volup", false),
            Step::Set("voldn", false),
            Step::Set("pedl", pedl),
        ]
    };
    let on = || {
        vec![
            Step::Delay(500 + settle_ms),
            Step::Set("battery", false),
            Step::Delay(900),
            Step::Set("usb0", false),
            Step::Delay(30),
        ]
    };
    let press = |hold_ms: u64| {
        vec![
            Step::Set("pkey", true),
            Step::Delay(hold_ms),
            Step::Set("pkey", false),
        ]
    };
    Ok(match action {
        Action::Off => [off(), buttons(false)].concat(),
        Action::On | Action::Cycle => [off(), buttons(false), on(), press(800)].concat(),
        Action::Edl => [
            off(),
            buttons(true),
            on(),
            press(1300),
            vec![Step::Set("pedl", false)],
        ]
        .concat(),
        Action::Clear => ["pedl", "volup", "voldn", "pkey"]
            .into_iter()
            .map(|n| Step::Set(n, false))
            .collect(),
        other => {
            return Err(ToolError::new(
                ErrorCode::HookNotConfigured,
                format!(
                    "{} is not offered on this PSoC board ({}); it offers {:?}",
                    other.as_str(),
                    profile.name,
                    boot_modes()
                ),
            ))
        }
    })
}

/// Boot modes offered for a PSoC board.
pub fn boot_modes() -> Vec<String> {
    vec![Action::Edl.as_str().to_string()]
}

/// The wire to a PSoC: a woken prompt, then one acknowledged command at a
/// time. Split out so sequences and refusals are testable without a board.
pub trait PsocLink {
    /// Get a `CMD >> ` prompt, proving something is listening.
    fn wake(&mut self) -> Result<()>;
    /// Send one command and return the lines it printed before `ok`.
    fn command(&mut self, cmd: &str) -> Result<Vec<String>>;
}

/// A PSoC whose board id has been checked against a known pin map.
pub struct Psoc<L: PsocLink> {
    pub link: L,
    pub profile: PsocProfile,
}

impl<L: PsocLink> Psoc<L> {
    /// Wake the PSoC, read its board id and bind the matching profile.
    /// Refuses an id without a transcribed pin map: driving another board's
    /// pin numbers would toggle lines nobody chose.
    pub fn identify(mut link: L) -> Result<Psoc<L>> {
        link.wake()?;
        let id = board_id(&mut link)?;
        let profile = PsocProfile::for_board_id(id).ok_or_else(|| {
            ToolError::new(
                ErrorCode::HookNotConfigured,
                format!(
                    "this PSoC reports board id {id}; conminer has the pin map for board id \
                     {SHIKRA_BOARD_ID} (TAC_PSOC_{SHIKRA_BOARD_ID}) only"
                ),
            )
            .with_hint("transcribe the board's TAC_PSOC_<id>.tcnf into conminer-core/src/psoc.rs")
        })?;
        Ok(Psoc { link, profile })
    }
}

/// `getboardid`: the first number the PSoC prints before `ok`.
pub fn board_id(link: &mut impl PsocLink) -> Result<u32> {
    let lines = link.command("getboardid")?;
    lines
        .iter()
        .find_map(|l| l.trim().parse::<u32>().ok())
        .ok_or_else(|| {
            ToolError::new(
                ErrorCode::HookFailed,
                format!("getboardid answered {lines:?}, not a board id"),
            )
        })
}

impl<L: PsocLink> PinSink for Psoc<L> {
    fn set(&mut self, name: &str, value: bool) -> Result<()> {
        let pin = self.profile.pin(name).ok_or_else(|| {
            ToolError::new(
                ErrorCode::HookNotConfigured,
                format!("no {name:?} pin on this PSoC board ({})", self.profile.name),
            )
        })?;
        self.link
            .command(&pin_command(pin, value))
            .map(|_| ())
            .map_err(|e| ToolError {
                message: format!("{name} = {}: {}", u8::from(value), e.message),
                ..e
            })
    }

    fn delay(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// The wire form of one pin write.
pub fn pin_command(pin: u8, value: bool) -> String {
    format!("pin {} {pin}", u8::from(value))
}

/// What the PSoC says about one line of a reply.
#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Ok,
    Rejected(String),
    Text(String),
    Skip,
}

/// Classify one received line of the reply to `cmd`. The firmware echoes
/// the command after its prompt (`CMD >> pin 1 53`), then prints its
/// output, then `ok`.
fn classify(line: &str, cmd: &str) -> Reply {
    let mut l = line.trim();
    while let Some(rest) = l.strip_prefix("CMD >>") {
        l = rest.trim();
    }
    if l.is_empty() || l == cmd {
        Reply::Skip
    } else if l == "ok" {
        Reply::Ok
    } else if l.contains("not recognized") {
        Reply::Rejected(l.to_string())
    } else {
        Reply::Text(l.to_string())
    }
}

/// The PSoC's CDC ACM tty, opened exclusively and in raw 115200 8N1.
pub struct TtyLink {
    file: std::fs::File,
    port: String,
    pending: Vec<u8>,
    timeout: Duration,
}

impl TtyLink {
    /// Open `port` for a whole action. The lock is held until drop, so two
    /// hooks never interleave commands on one PSoC.
    pub fn open(port: &str, timeout: Duration) -> Result<TtyLink> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(port)
            .map_err(|e| {
                ToolError::new(
                    ErrorCode::HookFailed,
                    format!("cannot open the PSoC port {port}: {e}"),
                )
            })?;
        let fd = file.as_raw_fd();
        // SAFETY: fd is a valid open descriptor owned by `file` for this
        // whole function, and the termios struct is fully initialised by
        // tcgetattr before it is read.
        unsafe {
            if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) != 0 {
                return Err(ToolError::new(
                    ErrorCode::HookFailed,
                    format!("the PSoC port {port} is held by another hook"),
                ));
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) != 0 {
                return Err(ToolError::new(
                    ErrorCode::HookFailed,
                    format!("{port} is not a tty: {}", std::io::Error::last_os_error()),
                ));
            }
            libc::cfmakeraw(&mut t);
            libc::cfsetispeed(&mut t, libc::B115200);
            libc::cfsetospeed(&mut t, libc::B115200);
            t.c_cflag |= libc::CLOCAL | libc::CREAD;
            t.c_cc[libc::VMIN] = 0;
            t.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &t) != 0 {
                return Err(ToolError::new(
                    ErrorCode::HookFailed,
                    format!(
                        "cannot set {port} to raw 115200: {}",
                        std::io::Error::last_os_error()
                    ),
                ));
            }
            libc::tcflush(fd, libc::TCIOFLUSH);
        }
        Ok(TtyLink {
            file,
            port: port.to_string(),
            pending: Vec::new(),
            timeout,
        })
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Write;
        let deadline = Instant::now() + self.timeout;
        let mut rest = bytes;
        while !rest.is_empty() {
            match self.file.write(rest) {
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(self.timed_out("write"));
                    }
                    self.wait(libc::POLLOUT, Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(ToolError::new(
                        ErrorCode::HookFailed,
                        format!("write to {}: {e}", self.port),
                    ))
                }
            }
        }
        Ok(())
    }

    /// Read what is available within `wait`, appending to `pending`.
    fn fill(&mut self, wait: Duration) -> Result<()> {
        use std::io::Read;
        if !self.wait(libc::POLLIN, wait) {
            return Ok(());
        }
        let mut buf = [0u8; 256];
        match self.file.read(&mut buf) {
            Ok(0) => Err(ToolError::new(
                ErrorCode::HookFailed,
                format!("{} closed (the PSoC left the bus?)", self.port),
            )),
            Ok(n) => {
                self.pending.extend_from_slice(&buf[..n]);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(ToolError::new(
                ErrorCode::HookFailed,
                format!("read from {}: {e}", self.port),
            )),
        }
    }

    fn wait(&self, events: libc::c_short, wait: Duration) -> bool {
        use std::os::unix::io::AsRawFd;
        let mut p = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events,
            revents: 0,
        };
        let ms = wait.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: one valid pollfd for the duration of the call.
        unsafe { libc::poll(&mut p, 1, ms) > 0 }
    }

    /// The next complete line, if one has arrived.
    fn take_line(&mut self) -> Option<String> {
        let i = self
            .pending
            .iter()
            .position(|b| *b == b'\n' || *b == b'\r')?;
        let line = String::from_utf8_lossy(&self.pending[..i]).into_owned();
        self.pending.drain(..=i);
        Some(line)
    }

    fn timed_out(&self, what: &str) -> ToolError {
        ToolError::new(
            ErrorCode::HookFailed,
            format!(
                "the PSoC on {} did not answer {what} within {} ms",
                self.port,
                self.timeout.as_millis()
            ),
        )
    }
}

impl PsocLink for TtyLink {
    fn wake(&mut self) -> Result<()> {
        self.write_all(b"\r")?;
        let deadline = Instant::now() + self.timeout;
        loop {
            if String::from_utf8_lossy(&self.pending).contains("CMD") {
                self.pending.clear();
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(self.timed_out("a carriage return with its CMD prompt"));
            }
            self.fill(deadline - now)?;
        }
    }

    fn command(&mut self, cmd: &str) -> Result<Vec<String>> {
        // Anything still buffered answered an earlier command.
        self.pending.clear();
        self.write_all(format!("{cmd}\r").as_bytes())?;
        let deadline = Instant::now() + self.timeout;
        let mut out = Vec::new();
        loop {
            while let Some(line) = self.take_line() {
                match classify(&line, cmd) {
                    Reply::Ok => return Ok(out),
                    Reply::Rejected(why) => {
                        return Err(ToolError::new(
                            ErrorCode::HookFailed,
                            format!("the PSoC refused {cmd:?}: {why}"),
                        ))
                    }
                    Reply::Text(t) => out.push(t),
                    Reply::Skip => {}
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(self.timed_out(&format!("{cmd:?} with ok")));
            }
            self.fill(deadline - now)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tac::run_sequence;

    /// Records every command and answers from a script.
    #[derive(Default)]
    struct FakeLink {
        sent: Vec<String>,
        board_id: Option<&'static str>,
        silent: bool,
        refuse: Option<&'static str>,
    }

    impl PsocLink for FakeLink {
        fn wake(&mut self) -> Result<()> {
            if self.silent {
                return Err(ToolError::new(ErrorCode::HookFailed, "no prompt"));
            }
            Ok(())
        }
        fn command(&mut self, cmd: &str) -> Result<Vec<String>> {
            self.sent.push(cmd.to_string());
            if self.refuse == Some(cmd) {
                return Err(ToolError::new(ErrorCode::HookFailed, "not recognized"));
            }
            if cmd == "getboardid" {
                return Ok(self
                    .board_id
                    .map(|s| vec![s.to_string()])
                    .unwrap_or_default());
            }
            Ok(Vec::new())
        }
    }

    fn wire(action: Action) -> Vec<String> {
        let p = PsocProfile::shikra();
        sequence(&p, action, 0)
            .unwrap()
            .iter()
            .filter_map(|s| match s {
                Step::Set(n, v) => Some(pin_command(p.pin(n).unwrap(), *v)),
                Step::Delay(_) => None,
            })
            .collect()
    }

    /// The pin writes psoc.py sends for the same vendor methods on the
    /// spike-001 EVK (its `--dry` output), which is what has been driving
    /// that board.
    #[test]
    fn sequences_match_the_vendor_script_on_the_wire() {
        assert_eq!(
            wire(Action::Off),
            ["pin 1 53", "pin 1 55", "pin 0 50", "pin 0 34", "pin 0 51", "pin 0 54"]
        );
        assert_eq!(
            wire(Action::On),
            [
                "pin 1 53", "pin 1 55", "pin 0 50", "pin 0 34", "pin 0 51", "pin 0 54", "pin 0 53",
                "pin 0 55", "pin 1 50", "pin 0 50"
            ]
        );
        assert_eq!(
            wire(Action::Edl),
            [
                "pin 1 53", "pin 1 55", "pin 0 50", "pin 0 34", "pin 0 51", "pin 1 54", "pin 0 53",
                "pin 0 55", "pin 1 50", "pin 0 50", "pin 0 54"
            ]
        );
        assert_eq!(wire(Action::Cycle), wire(Action::On));
    }

    #[test]
    fn edl_holds_the_strap_across_the_press_and_releases_it() {
        let steps = sequence(&PsocProfile::shikra(), Action::Edl, 0).unwrap();
        let set =
            |n: &'static str, v: bool| steps.iter().position(|s| *s == Step::Set(n, v)).unwrap();
        let press = set("pkey", true);
        assert!(set("pedl", true) < set("battery", false));
        assert_eq!(steps[press + 1], Step::Delay(1300));
        assert_eq!(steps.last(), Some(&Step::Set("pedl", false)));
    }

    #[test]
    fn settle_lengthens_the_off_time() {
        let steps = sequence(&PsocProfile::shikra(), Action::Cycle, 1500).unwrap();
        assert!(steps.contains(&Step::Delay(2000)), "{steps:?}");
    }

    #[test]
    fn clear_releases_every_strap_and_leaves_power_alone() {
        let steps = sequence(&PsocProfile::shikra(), Action::Clear, 0).unwrap();
        assert!(steps.iter().all(|s| matches!(s, Step::Set(_, false))));
        assert!(!steps
            .iter()
            .any(|s| matches!(s, Step::Set("battery" | "usb0", _))));
    }

    #[test]
    fn unmeasured_modes_are_refused() {
        for a in [Action::Uefi, Action::Fastboot, Action::SailEdl, Action::Eud] {
            let e = sequence(&PsocProfile::shikra(), a, 0).unwrap_err();
            assert_eq!(e.code, ErrorCode::HookNotConfigured, "{a:?}");
        }
        assert_eq!(boot_modes(), ["EDL"]);
    }

    #[test]
    fn identify_binds_the_known_board_id() {
        let link = FakeLink {
            board_id: Some("82"),
            ..Default::default()
        };
        let mut p = Psoc::identify(link).unwrap();
        assert_eq!(p.profile.board_id, 82);
        run_sequence(&mut p, &[Step::Set("pedl", true)]).unwrap();
        assert_eq!(p.link.sent, ["getboardid", "pin 1 54"]);
    }

    #[test]
    fn another_board_id_is_refused_before_any_pin_is_written() {
        let link = FakeLink {
            board_id: Some("13"),
            ..Default::default()
        };
        let e = Psoc::identify(link).err().unwrap();
        assert_eq!(e.code, ErrorCode::HookNotConfigured);
        assert!(e.message.contains("board id 13"), "{}", e.message);
    }

    #[test]
    fn a_silent_or_idless_psoc_is_refused() {
        let silent = FakeLink {
            silent: true,
            ..Default::default()
        };
        assert!(Psoc::identify(silent).is_err());
        let idless = FakeLink::default();
        let e = Psoc::identify(idless).err().unwrap();
        assert_eq!(e.code, ErrorCode::HookFailed);
    }

    #[test]
    fn a_refused_pin_stops_the_sequence_and_names_the_line() {
        let link = FakeLink {
            board_id: Some("82"),
            refuse: Some("pin 0 53"),
            ..Default::default()
        };
        let mut p = Psoc::identify(link).unwrap();
        let steps = sequence(&p.profile, Action::On, 0).unwrap();
        let steps: Vec<Step> = steps
            .into_iter()
            .filter(|s| !matches!(s, Step::Delay(_)))
            .collect();
        let e = run_sequence(&mut p, &steps).unwrap_err();
        assert!(e.message.starts_with("battery = 0"), "{}", e.message);
        assert_eq!(p.link.sent.last().unwrap(), "pin 0 53");
        assert!(
            !p.link.sent.iter().any(|c| c == "pin 1 50"),
            "pressed after a failure"
        );
    }

    /// A pty whose master end plays the PSoC firmware: prompt, echo, reply.
    /// `answer` maps a received command to its output lines, or None for
    /// silence.
    fn fake_psoc(
        answer: fn(&str) -> Option<Vec<&'static str>>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        use std::os::unix::io::FromRawFd;
        // SAFETY: plain libc pty setup; the master fd is owned by the File.
        let (master, slave) = unsafe {
            let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(m >= 0);
            assert_eq!(libc::grantpt(m), 0);
            assert_eq!(libc::unlockpt(m), 0);
            let name = std::ffi::CStr::from_ptr(libc::ptsname(m))
                .to_string_lossy()
                .into_owned();
            (std::fs::File::from_raw_fd(m), name)
        };
        let h = std::thread::spawn(move || {
            let mut master = master;
            let mut seen = Vec::new();
            let mut line = Vec::new();
            let mut buf = [0u8; 64];
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                let n = match master.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                for b in &buf[..n] {
                    if *b != b'\r' {
                        line.push(*b);
                        continue;
                    }
                    let cmd = String::from_utf8_lossy(&line).into_owned();
                    line.clear();
                    seen.push(cmd.clone());
                    let Some(out) = answer(&cmd) else { continue };
                    let mut r = format!("CMD >> {cmd}\r\n");
                    for l in out {
                        r.push_str(l);
                        r.push_str("\r\n");
                    }
                    r.push_str("CMD >> ");
                    let _ = master.write_all(r.as_bytes());
                }
                if seen.last().is_some_and(|c| c == "quit") {
                    break;
                }
            }
            seen
        });
        (slave, h)
    }

    fn firmware(cmd: &str) -> Option<Vec<&'static str>> {
        Some(match cmd {
            "" => vec![],
            "getboardid" => vec!["82", "ok"],
            c if c.starts_with("pin ") && c != "pin 1 99" => vec!["ok"],
            _ => vec!["Command not recognized."],
        })
    }

    #[test]
    fn tty_link_speaks_the_firmware_protocol() {
        let (port, fw) = fake_psoc(firmware);
        let link = TtyLink::open(&port, Duration::from_secs(2)).unwrap();
        let mut p = Psoc::identify(link).unwrap();
        run_sequence(&mut p, &[Step::Set("pedl", true), Step::Set("pedl", false)]).unwrap();
        let e = p.link.command("pin 1 99").unwrap_err();
        assert!(e.message.contains("not recognized"), "{}", e.message);
        p.link.write_all(b"quit\r").unwrap();
        let seen = fw.join().unwrap();
        assert_eq!(
            seen,
            ["", "getboardid", "pin 1 54", "pin 0 54", "pin 1 99", "quit"]
        );
    }

    #[test]
    fn tty_link_times_out_on_a_silent_psoc() {
        let (port, _fw) = fake_psoc(|_| None);
        let link = TtyLink::open(&port, Duration::from_millis(300)).unwrap();
        let e = Psoc::identify(link).err().unwrap();
        assert_eq!(e.code, ErrorCode::HookFailed);
        assert!(e.message.contains("did not answer"), "{}", e.message);
    }

    #[test]
    fn tty_link_refuses_a_missing_port_and_a_held_one() {
        let e = TtyLink::open("/nonexistent/psoc", Duration::from_millis(100))
            .err()
            .unwrap();
        assert_eq!(e.code, ErrorCode::HookFailed);
        let (port, _fw) = fake_psoc(firmware);
        let _held = TtyLink::open(&port, Duration::from_millis(100)).unwrap();
        let e = TtyLink::open(&port, Duration::from_millis(100))
            .err()
            .unwrap();
        assert!(e.message.contains("held by another hook"), "{}", e.message);
    }

    #[test]
    fn replies_are_classified_past_the_prompt_and_echo() {
        assert_eq!(classify("CMD >> pin 1 53", "pin 1 53"), Reply::Skip);
        assert_eq!(classify("ok", "pin 1 53"), Reply::Ok);
        assert_eq!(classify("82", "getboardid"), Reply::Text("82".into()));
        assert_eq!(
            classify("Command not recognized.", "x"),
            Reply::Rejected("Command not recognized.".into())
        );
        assert_eq!(classify("CMD >> ", "x"), Reply::Skip);
    }
}
