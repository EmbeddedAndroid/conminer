# TAC ("Alpaca") board controllers

A Qualcomm TAC is one FT4232H whose four channels are split by its EEPROM:
channels A and B are the board's UART consoles, C and D are 8-bit GPIO ports
wired to the SoC's power, reset and strap lines. conminer drives the GPIO
channels natively (`conminer tac-power`), recognises a board by its USB
product string, and keeps the GPIO channels out of the console list: opening
one as a tty asserts DTR and RTS, which is a write to those lines.

## Built-in boards

| Product string | Controller | Vendor config | Modes |
|---|---|---|---|
| `RIDE MICRO 4.0` | `tac` | `TAC_FTDI_37.tcnf` | EDL, SAIL_EDL, UEFI, FASTBOOT |
| `ALPACA-LITE MTP DEBUG BOARD` | `tac-mtp` | `TAC_FTDI_13.tcnf` | EDL, UEFI, FASTBOOT, EUD, USB_OFF, USB_ON |

The two wire power differently, so each has its own sequence family:

- **RIDE**: one level, `pwr_off`, holds the board off; EDL straps
  `sw_dnld` and `ss_force_edl` across the power-up. `md_resout` is read back
  as a power sense.
- **MTP (Alpaca-lite)**: off is `battery`, `usb0` and `usb1` all cut; on
  restores them and presses `pkey` for 800 ms. EDL holds `pedl` through the
  power-up and a 1300 ms key press; UEFI holds `volup` and the key for 20 s;
  FASTBOOT holds `voldn` from before power-on until `fastboot_hold_ms` after
  the power-key release (see below). `TC_READY_N` enables the board-side outputs and is
  set inside each sequence, after the power-off levels, so the board never
  sees a stale level. There is no feedback line: `power-state` reports
  `unknown` with the commanded state beside it. EUD holds the `eud` line
  from before power-on and leaves it held, so the early boot loader enables
  the Embedded USB Debugger; `clear` and every other power-on release it.
  USB_OFF and USB_ON cut and restore only the two VBUS feeds (`usb0`,
  `usb1`) while `battery` keeps the board running, so its USB controller
  sees the host go away (Linux refuses to suspend with a host attached).
  They are line modes: `boot_mode` runs them without opening a boot epoch
  (and its dry run lists no `would_open_epochs`), and any power-on or boot
  mode restores the normal levels.
  `pshold` forces the SoC's PS_HOLD high (vendor initial value: released).
  Held, it hides every PS_HOLD drop from the PMIC, so the board can never
  reset or power off by itself; every sequence that switches power releases
  it, and nothing asserts it.

Sequences are transcribed from the vendor's `.tcnf` scripts, except the
MTP's EUD mode, which the vendor script does not have, and the MTP's
FASTBOOT hold. The transcriptions and their timings are in
`crates/conminer-core/src/tac.rs`.

## FASTBOOT on the MTP

The vendor's `bootToFastboot` releases volume down 1.8 s after the power-key
press, which suits a boot loader that reads the key that early. U-Boot reads
it only after its storage and USB scans, measured at about 5 to 6 s after the
power-key release, and never saw it. conminer keeps volume down held for
`fastboot_hold_ms` after the release instead (default 10000), then lets go
once, without the vendor's closing re-press:

    off; pkey 0; volup 0; voldn 1; pedl 0
    on;  pkey 1; delay 800; pkey 0
    delay fastboot_hold_ms; voldn 0

The hold is a controller setting, so a node can tune it without a rebuild:

    [[controllers]]
    name = "tac-mtp"
    boot_mode = "conminer tac-power mode {mode} --fastboot-hold-ms {fastboot_hold_ms} --device {device}"
    fastboot_hold_ms = 10000

`conminer tac-power mode FASTBOOT --fastboot-hold-ms N --dry-run --device
<console>` prints the exact pin sequence without driving anything. Holds over
50000 ms are refused: the whole sequence must fit in the hook timeout.

### Verifying the entry

A FASTBOOT entry is proven by the board's own fastboot device, not by the
hook's exit code. Name the file holding the serial the board's fastboot
gadget presents (U-Boot's `serial#`, or the stock boot loader's) on the
board's console:

    [devices."/dev/serial/by-id/usb-FTDI_ALPACA-LITE_MTP_DEBUG_BOARD_<serial>-if00-port0"]
    fastboot_serial_file = "/exports/<board>/fastboot-serial"

`boot_mode FASTBOOT` then waits up to `hooks.fastboot_settle_s` (default 20)
after the sequence for a USB device carrying the fastboot interface (class
0xff, subclass 0x42, protocol 0x03) with exactly that serial. The serial alone
is not enough, because the board's running OS can present it too.

- Found: the response carries `fastboot: {found: true, usb_id, port,
  waited_ms}`.
- Not found: the call fails with `FASTBOOT_NOT_ENTERED`. The board WAS
  actuated; `detail.boot_id` names the boot it started, and
  `detail.fastboot.seen` lists the fastboot devices that were on the bus
  (another board's, or this board's with a different serial).
- No file configured, or unreadable or empty: the mode runs and says
  `fastboot: {checked: false, why}`.

The file is read on every call, so updating it when the boot loader changes
needs no restart.

## Reading the lines back

The GPIO channels are claimed with `USBDEVFS_DISCONNECT_CLAIM`, so the
kernel rebinds `ftdi_sio` to them when the hook exits and they reappear as
ttys. The levels survive the rebind, but whatever opens such a tty writes
the pins: in async bit-bang every byte is the new level. ModemManager's
`AT\r` probe left 0x0D on both buses of an MTP, which holds the power key,
both volume keys and PS_HOLD, and the PMIC reset the board every 15 s
("keypad S3").

So conminer does not trust the hook's account of the levels:

- `tac-power boot-overrides` reads the strap and key lines off the chip
  without claiming anything (`PEDL VOLUP VOLDN EUD PKEY PSHOLD` on the MTP,
  `SW_DNLD SS_FORCE_EDL UEFI USB2 KPD_PWR` on the RIDE). It is the
  profile's `boot_overrides` hook, so `boot_overrides`, `diagnose` and the
  dashboard show what is held, and `normal_boot` proves its release by
  reading them.
- Every action prints the levels it left as `commanded NAME=0|1`. After
  `power`, `boot_mode` and `normal_boot`, conminer waits the profile's
  `readback_settle_ms` (5000 for both TAC profiles), reads the lines again
  and compares. The response carries `pin_readback` (`match`, `unknown`,
  or `unverified` without a read hook). A line that reads differently from
  what the action left fails the call with `PIN_READBACK_MISMATCH`;
  `detail.pin_readback.mismatched` names the lines and `detail.boot_id` the
  boot the action started.
- `mode clear` on the MTP also releases `pshold`.

## ModemManager

conminer keeps ModemManager off every TAC type in its catalogue with one
udev rule per product, matched by the FT4232H's VID:PID and the product
string, never by serial:

    ACTION!="remove", SUBSYSTEMS=="usb", ATTRS{idVendor}=="0403", ATTRS{idProduct}=="6011", ATTRS{product}=="ALPACA-LITE MTP DEBUG BOARD", ENV{ID_MM_DEVICE_IGNORE}="1"

discoveryd writes the file as `77-conminer-modem-ignore.rules` into
`discovery.modem_rules_dir` (default `/run/udev/rules.d`, bind-mounted
writable by the compose file) at every start, and adds a line for every
`.tcnf` dropped into `tac.d`. udevd picks the change up at its next event,
and the TAC's GPIO ttys are re-created by the next action, so the rule is in
force from then on. A host running conminer outside compose installs it by
hand:

    conminer modem-rules > /etc/udev/rules.d/77-conminer-modem-ignore.rules
    udevadm control --reload

The same file ships in the tree as `udev/77-conminer-modem-ignore.rules`.

`diagnose.modem_manager` reads the live udev record of each GPIO tty:
`exposed` (a ModemManager candidate without the ignore flag; the verdict
says so), `guarded`, `unknown` (no record could be read) or
`not_applicable` (not a TAC on this host). mcpd needs `/run/udev` mounted
read-only for this.

## Physical switches

On the MTP the Alpaca-lite only drives the board when the `ALPACA DISABLE`
switch (S5-6 on the label) is off. With it on, every action reports success
and nothing happens.

## Another board type

A board whose `.tcnf` names its product in `usb_descriptor` loads from
`/etc/conminer/tac.d` (or `CONMINER_TAC_DIR`) without a rebuild; pins named
`battery` and `pkey` select the MTP sequences, anything else the RIDE ones.
It also needs a controller profile whose glob matches the product string in
the by-id name.

## PSoC TACs

Some TACs carry a PSoC instead of FTDI GPIO channels. The PSoC enumerates
as a Qualcomm "Embedded Power Measurement (EPM)" device (`05c6:9302`) and
takes text commands on its CDC ACM interface; the board's UARTs are a stock
FT4232H (`Quad RS232-HS`) beside it on the harness hub. The `tac-psoc`
profile drives it with `conminer psoc-power`, the vendor pytac protocol
without the interpreter: a carriage return wakes a `CMD >> ` prompt, each
`pin <value> <number>` must be answered `ok`, and a missing or refused
answer stops the sequence and fails the hook. Before any pin is written the
hook reads `getboardid` and refuses a board id it has no pin map for.

| Board id | Vendor config | Board | Modes |
|---|---|---|---|
| 82 | `TAC_PSOC_82.tcnf` (SHIKRA PSOC) | Eliza EVK | EDL |

Sequences are the vendor script's, with values as pytac writes them (its
`PsocPin.set` ignores `inverted`, so `battery 1` cuts the battery):

    off:  battery 1; usb0 1; pkey 0; volup 0; voldn 0; pedl 0
    on:   off; delay 500 + off_settle; battery 0; delay 900; usb0 0;
          delay 30; pkey 1; delay 800; pkey 0
    EDL:  off with pedl 1; the same power-up; pkey 1; delay 1300; pkey 0;
          pedl 0
    clear: pedl 0; volup 0; voldn 0; pkey 0

`usb1` is disabled in the config and skipped. EDL releases its strap itself,
so the board is in EDL when `boot_mode EDL` returns and nothing is held
across the next boot: `normal_boot` is `mode clear` and a power cycle.
UEFI and FASTBOOT exist in the vendor script but are not offered until they
are measured on a board. The PSoC cannot read a pin back and the board has
no sense line, so `power-state` answers `unknown` without opening the port;
`diagnose` is what tells off from EDL from a silent prompt.

`conminer psoc-power <on|off|cycle|mode EDL|mode clear> --port <PSoC> --dry-run`
prints the pin writes without opening anything; `id` reads the board id and
firmware version.

The PSoC is kept out of discovery: ser2net holding it would split the
replies the hook waits for, so nothing can send it raw commands through a
console any more.

### Binding the console

A harness whose hub sits directly on a root port (`usb-0:2.1` for the
consoles, `usb-0:2.2` for the PSoC) puts the two in different topology
groups, and conminer refuses to bind a controller across groups. Name the
controller on the console instead:

    [devices."/dev/serial/by-id/usb-FTDI_Quad_RS232-HS-if00-port0"]
    controller = "/dev/serial/by-id/usb-QUALCOMM_Inc._Embedded_Power_Measurement__EPM__device_<serial>-if01"

A bound console uses the profile whose `match` glob takes that controller,
and only that controller: if it is not on the bus the console has no power
hook, and its `controller_refusal` reads `bound_absent`. Its sibling consoles stay unbound and get no buttons; actuate the
board through the bound one.

### Flashing

Flash is the generic `qdl-flash` hook (flash-hooks.md) on the same console,
with the board's EDL serial in its stage's `edl-serial` file so qdl only
ever talks to this board: `boot_mode EDL`, then `flash`, then
`normal_boot`.
