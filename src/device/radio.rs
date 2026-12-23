// SPDX-License-Identifier: MIT
//! The LR2021 LoRa radio. One task owns it: it listens all the time and transmits only for a paired relay, for a test
//! the administrator started here, or to answer one after being told to. The task never touches flash: its stack is in
//! PSRAM.
use super::*;
use crate::{Exchange, lora::*, pairing::is_pairing_packet, radio::*};
use embedded_hal::{
    digital::{ErrorType, InputPin, OutputPin},
    spi::SpiBus,
};
use esp_idf_svc::hal::{
    gpio::{Gpio4, Gpio5, Gpio6, Gpio7, Gpio45, GpioError, Input, Output},
    spi::{
        SPI2, SpiBusDriver, SpiDriver, SpiError,
        config::{Config, DriverConfig},
    },
    task::block_on,
};
use lr2021::{
    BusyBlocking, Lr2021, Lr2021Error,
    lora::{HeaderType, Ldro, LoraBw, LoraCr, LoraModulationParams, LoraPacketParams, Sf},
    radio::{FallbackMode, PaLfMode, PacketType, RampTime, RxBoost, RxPath},
    status::{IRQ_MASK_CRC_ERROR, IRQ_MASK_HEADER_ERR, IRQ_MASK_RX_DONE, IRQ_MASK_TIMEOUT, IRQ_MASK_TX_DONE, Intr},
    system::{AdcRes, ChipMode, DioNum, LfClock, TcxoVoltage, clear_errors_cmd},
};
use std::{
    collections::VecDeque,
    sync::mpsc::{Receiver, TryRecvError},
};

/// In PSRAM. Compressing content takes most of it.
const STACK: usize = 128 * 1024;
/// Radio timeouts count in periods of its 32.768 kHz clock.
const TICKS_PER_MS: u32 = 33;
/// While idle the noise is measured this often. The longest packet spans 12 measurements.
const IDLE_MS: u64 = 200;
const PACKET_LEVELS: usize = 12;
/// Uptime at which the radio is started, after the rush of Wi-Fi, BLE and storage at boot.
const START_MS: u64 = 10_000;
/// Where the receiver is calibrated, a multiple of 4 and within 50 MHz of the frequency in use. At that frequency
/// itself it often failed where mobile phone masts at 791 to 821 MHz came in strongly; at 888 MHz and above it did
/// not.
const CALIBRATION_MHZ: u16 = 900;
/// How often a remote relay looks for urgent news, how long it stays quiet after hearing from its bridge, and how long
/// it waits for an answer at first and at most.
const NEWS_LOOK_MS: u64 = 2000;
const NEWS_QUIET_MS: u64 = 6000;
const NEWS_WAIT_MS: std::ops::RangeInclusive<u64> = 10_000..=600_000;
/// The answering relay gives the other one time to switch from sending to listening.
const ANSWER_DELAY_MS: u64 = 40;

/// Amplifier settings for -10 to 22 dBm, as Seeed measured them for this board at 902 MHz: half-decibel power, duty
/// cycle and slices. From the board definition in Seeed's Zephyr workspace.
const POWER: [(i8, u8, u8); 33] = [
    (-18, 3, 6),
    (-13, 2, 5),
    (-13, 6, 1),
    (-6, 6, 0),
    (4, 1, 0),
    (4, 2, 0),
    (2, 1, 3),
    (14, 0, 0),
    (9, 0, 3),
    (11, 3, 0),
    (16, 1, 0),
    (11, 7, 0),
    (18, 2, 0),
    (16, 5, 0),
    (17, 7, 0),
    (21, 1, 2),
    (25, 3, 0),
    (32, 0, 1),
    (32, 2, 0),
    (27, 3, 1),
    (32, 2, 1),
    (28, 5, 1),
    (30, 5, 1),
    (34, 4, 1),
    (31, 5, 4),
    (34, 4, 4),
    (34, 5, 6),
    (39, 3, 5),
    (37, 6, 6),
    (40, 5, 5),
    (41, 7, 4),
    (43, 7, 4),
    (44, 7, 7),
];

pub(super) struct Pins {
    pub spi: SPI2<'static>,
    pub sclk: Gpio4<'static>,
    pub miso: Gpio5<'static>,
    pub mosi: Gpio6<'static>,
    pub busy: Gpio7<'static>,
    /// Already high, so that the chip came out of its reset deselected.
    pub select: PinDriver<'static, Output>,
    pub interrupt: Gpio45<'static>,
}

/// The driver wants its reset and chip select lines to be of one type. Reset is on the I2C expander, which the board
/// task owns: it resets the chip at boot and on request.
enum Line {
    Select(PinDriver<'static, Output>),
    Reset,
}

impl ErrorType for Line {
    type Error = GpioError;
}

impl OutputPin for Line {
    fn set_low(&mut self) -> std::result::Result<(), GpioError> {
        match self {
            Line::Select(pin) => OutputPin::set_low(pin),
            Line::Reset => Ok(()),
        }
    }

    fn set_high(&mut self) -> std::result::Result<(), GpioError> {
        match self {
            Line::Select(pin) => OutputPin::set_high(pin),
            Line::Reset => Ok(()),
        }
    }
}

/// The busy line. The driver allows some answers 1 ms and gives up when that has passed, even if this task was merely
/// held up by Wi-Fi or a flash write meanwhile. So a busy chip gets its time here, before the driver hears of it.
struct Busy(PinDriver<'static, Input>);

impl Busy {
    const PATIENCE_MS: u64 = 50;

    fn wait_ready(&self) -> bool {
        // Most commands take microseconds.
        for _ in 0..200 {
            if self.0.is_low() {
                return true;
            }
        }
        let end = millis() + Self::PATIENCE_MS;
        while self.0.is_high() && millis() < end {
            wait(1);
        }
        self.0.is_low()
    }
}

impl ErrorType for Busy {
    type Error = GpioError;
}

impl InputPin for Busy {
    fn is_high(&mut self) -> std::result::Result<bool, GpioError> {
        Ok(!self.wait_ready())
    }

    fn is_low(&mut self) -> std::result::Result<bool, GpioError> {
        Ok(self.wait_ready())
    }
}

/// The driver is async, but ESP-IDF's SPI driver is async only without its interrupt handler in IRAM. Commands take
/// microseconds, so each transfer simply blocks this task.
struct Bus(SpiBusDriver<'static, SpiDriver<'static>>);

impl embedded_hal::spi::ErrorType for Bus {
    type Error = SpiError;
}

impl embedded_hal_async::spi::SpiBus for Bus {
    async fn read(&mut self, words: &mut [u8]) -> std::result::Result<(), SpiError> {
        SpiBus::read(&mut self.0, words)
    }

    async fn write(&mut self, words: &[u8]) -> std::result::Result<(), SpiError> {
        SpiBus::write(&mut self.0, words)
    }

    async fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> std::result::Result<(), SpiError> {
        SpiBus::transfer(&mut self.0, read, write)
    }

    async fn transfer_in_place(&mut self, words: &mut [u8]) -> std::result::Result<(), SpiError> {
        SpiBus::transfer_in_place(&mut self.0, words)
    }

    async fn flush(&mut self) -> std::result::Result<(), SpiError> {
        SpiBus::flush(&mut self.0)
    }
}

type Chip = Lr2021<Line, Bus, BusyBlocking<Busy>>;
type RadioResult<T> = std::result::Result<T, Lr2021Error>;

struct Radio {
    chip: Chip,
    interrupt: PinDriver<'static, Input>,
    /// Answer tests at this power.
    respond: Option<i8>,
    /// Levels measured lately. They count as noise once no packet turns out to have caused them.
    levels: VecDeque<f32>,
    report: Report,
    /// Several as a bridge, one as a remote relay.
    links: Vec<Link>,
}

/// The pairing with another relay.
struct Link {
    config: LinkConfig,
    end: Side,
    /// Bridge: when to turn to this remote relay.
    schedule: Schedule,
    /// Remote: when to look for urgent news again, and how long to wait if the bridge does not react to it.
    news_at: u64,
    news_wait: u64,
    /// Remote: somebody pressed BOOT.
    asking: Asking,
    /// Bridge: the remote relay asked for the next exchange.
    asked: bool,
    report: LinkReport,
}

enum Side {
    Bridge(Box<Bridge>),
    Remote(Box<Remote>),
}

/// What status shows of a link.
#[derive(Clone)]
struct LinkReport {
    role: Role,
    peer: String,
    state: &'static str,
    /// Uptime of the last exchange that worked, in milliseconds.
    last: Option<u64>,
    exchanges: u32,
    failed: u32,
    /// Records stored by the remote relay, and its reports the bridge fetched.
    stored: u32,
    reports: u32,
    repeats: u32,
    handshakes: u32,
    dropped: u32,
    /// How long the latest exchange with something to store took, in milliseconds.
    took: u64,
    heard: Option<Signal>,
    /// When `heard` and `peer_heard` were measured: uptime in milliseconds.
    heard_at: u64,
    peer_heard: Option<Signal>,
    peer_heard_at: u64,
    /// Somebody pressed BOOT and waits for the answer.
    asking: bool,
    /// Bridge: the version of the link the remote relay speaks.
    version: Option<u8>,
}

/// A record on its way from the radio task to the main task, and whether that accepted it.
#[derive(Default)]
pub(super) enum Inbox {
    #[default]
    Empty,
    Record(Vec<u8>),
    Stored(bool),
}

/// Main task: store a record the radio received.
pub(super) fn store_record(d: &Device) {
    let inbox = || d.status.radio_inbox.lock().unwrap_or_else(|e| e.into_inner());
    let record = match &mut *inbox() {
        Inbox::Record(record) => std::mem::take(record),
        _ => return,
    };
    let result = d.with(|r| r.accept_radio_record(&record, seconds(), utc()));
    if let Err(e) = &result {
        eprintln!("Radio: record refused: {e:?}");
    }
    *inbox() = Inbox::Stored(result.is_ok());
}

/// What status shows. Kept as numbers: as JSON the results took several KiB of internal RAM.
#[derive(Default, Clone)]
pub(super) struct Report {
    state: &'static str,
    error: Option<String>,
    firmware: String,
    /// Time on air since the start.
    airtime_us: u64,
    received: u32,
    damaged: u32,
    /// Times the chip was set up again after an error.
    restarts: u32,
    noise: Range,
    /// The radio's supply in millivolts just before and right after sending, and how often its amplifier's overload
    /// protection acted, since the latest test command.
    supply_before: Range,
    supply_after: Range,
    overloads: u32,
    test: Option<Test>,
    links: Vec<LinkReport>,
    /// Free stack of the radio task, in bytes.
    stack: u32,
}

#[derive(Clone)]
struct Test {
    run: u16,
    power_dbm: i8,
    results: Vec<Outcome>,
}

/// The test packets of one size.
#[derive(Default, Clone)]
struct Outcome {
    size: u8,
    sent: u16,
    answered: u16,
    round_trip: Range,
    /// RSSI and SNR at the answering relay, then here.
    there: [Range; 2],
    back: [Range; 2],
}

impl Report {
    pub(super) fn json(&self) -> serde_json::Value {
        if let Some(error) = &self.error {
            return json!({"state":self.state,"error":error});
        }
        let test = self.test.as_ref().map(|test| {
            let results: Vec<_> = test.results.iter().map(Outcome::json).collect();
            json!({"run":format!("{:04x}", test.run),"power_dbm":test.power_dbm,"results":results})
        });
        // No radio task has ever written here.
        if self.state.is_empty() {
            return json!({"state":"off"});
        }
        json!({
            "state":self.state,"firmware":self.firmware,"frequency_hz":FREQUENCY_HZ,
            "airtime_s":self.airtime_us / 1_000_000,"received":self.received,"damaged":self.damaged,
            "restarts":self.restarts,"noise_dbm":self.noise.json(),
            "supply_before_mv":self.supply_before.json(),"supply_after_mv":self.supply_after.json(),
            "amplifier_overloads":self.overloads,"stack_free":self.stack,"test":test,
            "links":self.links.iter().map(LinkReport::json).collect::<Vec<_>>()
        })
    }

    /// What the OLED shows about the LoRa links; nothing without any or while the radio is off.
    pub(super) fn screen(&self) -> Option<String> {
        if self.state == "off" {
            return None;
        }
        if let Some(link) = self.links.iter().find(|link| link.role == Role::Remote) {
            let aged = |signal: Option<Signal>, at: u64| signal.map(|s| (s, millis().saturating_sub(at) / 1000));
            let bridge = link.peer.get(6..).unwrap_or_default();
            let here = aged(link.heard, link.heard_at);
            let home = aged(link.peer_heard, link.peer_heard_at);
            return Some(remote_link_lines(link.look(), bridge, here, home));
        }
        let links: Vec<_> = self.links.iter().map(|link| (link.look(), link.heard)).collect();
        bridge_link_line(&links)
    }
}

impl LinkReport {
    fn new(config: &LinkConfig) -> Self {
        LinkReport {
            role: config.role,
            peer: config.peer.clone(),
            state: "waiting",
            last: None,
            exchanges: 0,
            failed: 0,
            stored: 0,
            reports: 0,
            repeats: 0,
            handshakes: 0,
            dropped: 0,
            took: 0,
            heard: None,
            heard_at: 0,
            peer_heard: None,
            peer_heard_at: 0,
            asking: false,
            version: None,
        }
    }

    fn json(&self) -> serde_json::Value {
        let signal = |s: Option<Signal>| s.map(|s| json!([s.rssi_dbm, s.snr_db()]));
        let ago = |s: Option<Signal>, at: u64| s.map(|_| millis().saturating_sub(at) / 1000);
        json!({
            "role":self.role,"peer":self.peer,"state":self.state,
            "last_s_ago":self.last.map(|at| millis().saturating_sub(at) / 1000),
            "exchanges":self.exchanges,"failed":self.failed,"stored":self.stored,"reports":self.reports,"repeats":self.repeats,
            "handshakes":self.handshakes,"dropped":self.dropped,"last_ms":self.took,
            "heard_dbm_db":signal(self.heard),"heard_s_ago":ago(self.heard, self.heard_at),
            "peer_heard_dbm_db":signal(self.peer_heard),"peer_heard_s_ago":ago(self.peer_heard, self.peer_heard_at),
            "asking":self.asking,"version":self.version
        })
    }

    /// The other relay was heard just now.
    fn hears(&mut self, signal: Signal) {
        (self.heard, self.heard_at) = (Some(signal), millis());
    }

    /// The link in short, for the OLED.
    fn look(&self) -> LinkState {
        match self.state {
            _ if self.asking => LinkState::Asking,
            "waiting" => LinkState::Waiting,
            "no answer" => LinkState::Silent,
            _ => LinkState::Answers,
        }
    }

    /// Development: whether to pretend that the packet just received got lost.
    fn lose(&mut self, config: &LinkConfig) -> bool {
        let percent = u32::from(config.drop_percent);
        let lost = percent > 0 && unsafe { sys::esp_random() } % 100 < percent;
        self.dropped += u32::from(lost);
        lost
    }
}

impl Outcome {
    fn json(&self) -> serde_json::Value {
        json!({
            "size":self.size,"airtime_ms":airtime_us(self.size.into()) / 1000,"sent":self.sent,
            "answered":self.answered,"round_trip_ms":self.round_trip.json(),
            "there_rssi_dbm":self.there[0].json(),"there_snr_db":self.there[1].json(),
            "back_rssi_dbm":self.back[0].json(),"back_snr_db":self.back[1].json()
        })
    }
}

struct Packet {
    bytes: Vec<u8>,
    signal: Signal,
}

/// Lowest, mean and highest of a series.
#[derive(Default, Clone)]
struct Range {
    low: f32,
    high: f32,
    sum: f32,
    count: u32,
}

impl Range {
    fn add(&mut self, value: f32) {
        (self.low, self.high) = match self.count {
            0 => (value, value),
            _ => (self.low.min(value), self.high.max(value)),
        };
        self.sum += value;
        self.count += 1;
    }

    fn json(&self) -> serde_json::Value {
        let round = |value: f32| (f64::from(value) * 10.0).round() / 10.0;
        match self.count {
            0 => serde_json::Value::Null,
            n => json!([round(self.low), round(self.sum / n as f32), round(self.high)]),
        }
    }
}

/// Start the radio task, the only code that drives the radio. Call it only when the configuration asks for LoRa.
/// Without a working radio the relay carries on; status shows why.
pub(super) fn start(d: Arc<Device>, pins: Pins) {
    // The board task releases the radio from reset well before START_MS.
    d.status.radio_reset.store(true, Relaxed);
    let (sender, commands) = sync_channel(1);
    let _ = d.status.radio_commands.set(sender);
    let device = d.clone();
    d.status.radio.lock().unwrap_or_else(|e| e.into_inner()).state = "starting";
    if let Err(e) = spawn_task(c"radio", STACK, StackIn::Psram, move || {
        wait(START_MS.saturating_sub(millis()));
        match open(pins) {
            Ok(radio) => run(&device, radio, &commands),
            Err(e) => fail(&device, &format!("{e:#}")),
        }
    }) {
        fail(&d, &e);
    }
}

fn fail(d: &Device, reason: &str) {
    eprintln!("Radio: {reason}");
    let mut report = d.status.radio.lock().unwrap_or_else(|e| e.into_inner());
    (report.state, report.error) = ("failed", Some(reason.into()));
}

fn radio_error(step: &'static str) -> impl FnOnce(Lr2021Error) -> anyhow::Error {
    move |e| anyhow::anyhow!("{step}: {e:?}")
}

fn open(pins: Pins) -> anyhow::Result<Radio> {
    let busy = Busy(PinDriver::input(pins.busy, Pull::Up)?);
    let interrupt = PinDriver::input(pins.interrupt, Pull::Down)?;
    let spi = SpiDriver::new(pins.spi, pins.sclk, pins.mosi, Some(pins.miso), &DriverConfig::new())?;
    let bus = SpiBusDriver::new(spi, &Config::new().baudrate(8.MHz().into()).polling(true))?;
    let chip = Lr2021::new_blocking(Line::Reset, busy, Bus(bus), Line::Select(pins.select));
    Ok(Radio {
        chip,
        interrupt,
        respond: None,
        levels: VecDeque::new(),
        report: Report::default(),
        links: Vec::new(),
    })
}

/// The settings after a reset. `step` names the command at work, for the log.
async fn set_up(
    chip: &mut Chip,
    patched: bool,
    step: &mut &'static str,
) -> RadioResult<(bool, bool, bool, bool, bool)> {
    *step = "standby";
    chip.set_chip_mode(ChipMode::StandbyRc).await?;
    *step = "regulator";
    chip.set_regulator_mode(true).await?;
    // The module's oscillator takes 3.3 V from the radio and settles in 3 ms. Unlike other times, this one counts
    // periods of the 32 MHz clock.
    *step = "oscillator";
    chip.set_tcxo(TcxoVoltage::Tcxo3v3, 5 * 32_000).await?;
    // The chip starts without that oscillator and has noted it as an error.
    *step = "clear errors";
    chip.cmd_wr(&clear_errors_cmd()).await?;
    *step = "calibration";
    chip.calibrate(true, true, true, true, true, true).await?;
    *step = "slow clock";
    chip.set_lf_clk(LfClock::Rc).await?;
    *step = "frequency";
    chip.set_rf(FREQUENCY_HZ).await?;
    *step = "receive path";
    chip.set_rx_path(RxPath::LfPath, RxBoost::Max).await?;
    *step = "front end calibration";
    chip.calib_fe(&[CALIBRATION_MHZ / 4]).await?;
    *step = "packet type";
    chip.set_packet_type(PacketType::Lora).await?;
    let modulation = LoraModulationParams::new(Sf::Sf8, LoraBw::Bw62, LoraCr::Cr4Ham12Si, Ldro::Off);
    *step = "modulation";
    chip.set_lora_modulation(&modulation).await?;
    // Semtech's patch does this itself.
    if !patched {
        *step = "regulator tuning";
        chip.patch_simo(None).await?;
    }
    *step = "sync word";
    chip.set_lora_syncword(SYNC_WORD).await?;
    // Keep the oscillator running after a packet: listening starts sooner, and the supply can be measured.
    *step = "fallback mode";
    chip.set_fallback(FallbackMode::StandbyXosc).await?;
    *step = "interrupts";
    chip.set_dio_irq(
        DioNum::Dio8,
        Intr::new(IRQ_MASK_RX_DONE | IRQ_MASK_TX_DONE | IRQ_MASK_TIMEOUT | IRQ_MASK_CRC_ERROR | IRQ_MASK_HEADER_ERR),
    )
    .await?;
    *step = "error flags";
    let errors = chip.get_errors().await?;
    Ok((
        errors.hf_xosc_start(),
        errors.pll_lock(),
        errors.pll_calib(),
        errors.hf_rc_calib(),
        errors.lf_rc_calib(),
    ))
}

/// Load Semtech's patch, which the chip forgets at every reset, and see that the chip took it. Returns its version.
async fn load_patch(chip: &mut Chip) -> anyhow::Result<String> {
    use super::radio_patch::*;
    /// Words in one command.
    const BLOCK: usize = 32;
    for (index, block) in WORDS.chunks(BLOCK).enumerate() {
        let [_, high, middle, low] = (ADDRESS + (index * BLOCK * 4) as u32).to_be_bytes();
        let mut command = vec![0x01, 0x04, high, middle, low];
        command.extend(block.iter().flat_map(|word| word.to_be_bytes()));
        chip.cmd_wr(&command).await.map_err(radio_error("write"))?;
    }
    chip.cmd_wr(&ENABLE).await.map_err(radio_error("enable"))?;
    let loaded = chip.rd_reg(LOADED_ADDRESS).await.map_err(radio_error("check"))?;
    let version = chip.rd_reg(VERSION_ADDRESS).await.map_err(radio_error("version"))?;
    anyhow::ensure!(
        [loaded, version & 0x00ff_ff00] == [WORDS[0], WORDS[1] & 0x00ff_ff00],
        "the chip answers {loaded:08x} {version:08x}"
    );
    Ok(format!("{:02x}.{:02x}", version >> 16 & 0xff, version >> 8 & 0xff))
}

/// Bring the chip up for LoRa. Returns its firmware version, with that of the patch.
async fn configure(chip: &mut Chip) -> anyhow::Result<String> {
    // Each answer carries the status of the command before it, so the first one after a reset may report an error. The
    // driver then leaves the chip selected; waking it up deselects it.
    for _ in 0..3 {
        match chip.get_status().await {
            Ok(_) => break,
            Err(e) => println!("Radio: first command: {e:?}, {:?}", chip.status().reset_src()),
        }
        chip.wake_up().await.map_err(radio_error("Busy"))?;
    }
    let version = chip.get_version().await.map_err(radio_error("No answer"))?;
    let version = format!("{}.{}", version.major(), version.minor());
    let patch = load_patch(chip).await;
    let version = match &patch {
        Ok(patch) => format!("{version} patch {patch}"),
        // It works without, as before there was one.
        Err(e) => {
            eprintln!("Radio: Semtech's patch did not load: {e:#}");
            chip.wake_up().await.map_err(radio_error("Busy"))?;
            version
        }
    };
    println!("Radio: LR2021 firmware {version}");
    let mut step = "";
    let errors = set_up(chip, patch.is_ok(), &mut step)
        .await
        .map_err(|e| anyhow::anyhow!("Setup, {step} or the step before: {e:?}"))?;
    if errors != (false, false, false, false, false) {
        println!("Radio: error flags oscillator, PLL lock, PLL, HF RC, LF RC: {errors:?}");
    }
    Ok(version)
}

fn packet_params(len: usize) -> LoraPacketParams {
    LoraPacketParams::new(PREAMBLE_SYMBOLS, len as u8, HeaderType::Explicit, true, false)
}

impl Radio {
    async fn listen(&mut self) -> RadioResult<()> {
        // The radio refuses new packet settings while it receives.
        self.chip.set_chip_mode(ChipMode::StandbyXosc).await?;
        self.chip.set_lora_packet(&packet_params(MAX_PACKET)).await?;
        self.chip.clear_rx_fifo().await?;
        self.chip.get_and_clear_irq().await?;
        self.chip.set_rx_continous().await
    }

    /// Wait up to `wait_ms` for a packet.
    async fn receive(&mut self, wait_ms: u64) -> RadioResult<Option<Packet>> {
        let end = millis() + wait_ms;
        while self.interrupt.is_low() {
            if millis() >= end {
                return Ok(None);
            }
            wait(2);
        }
        let interrupts = self.chip.get_and_clear_irq().await?;
        if interrupts.crc_error() || interrupts.header_err() {
            self.report.damaged += 1;
            self.chip.clear_rx_fifo().await?;
            return Ok(None);
        }
        if !interrupts.rx_done() {
            return Ok(None);
        }
        let len = usize::from(self.chip.get_rx_pkt_len().await?).min(MAX_PACKET);
        let mut bytes = vec![0; len];
        self.chip.rd_rx_fifo_to(&mut bytes).await?;
        let status = self.chip.get_lora_packet_status().await?;
        self.chip.clear_rx_fifo().await?;
        self.report.received += 1;
        let signal = Signal {
            rssi_dbm: -((status.rssi_pkt() / 2) as i16),
            snr_quarters: status.snr_pkt(),
        };
        Ok(Some(Packet { bytes, signal }))
    }

    /// The radio's supply voltage in millivolts, if it could be measured now. Never while sending: that locks the chip
    /// up until its next reset.
    async fn supply(&mut self) -> RadioResult<Option<f32>> {
        match self.chip.get_vbat(AdcRes::Res11bit).await {
            Ok(level) => Ok(Some(level.into())),
            Err(_) => {
                // The driver leaves the chip selected after an error, and the next answer still reports it.
                self.chip.wake_up().await?;
                if self.chip.get_status().await.is_err() {
                    self.chip.wake_up().await?;
                }
                Ok(None)
            }
        }
    }

    /// Start new measurements of the supply.
    fn reset_supply(&mut self) {
        self.report.supply_before = Range::default();
        self.report.supply_after = Range::default();
        self.report.overloads = 0;
    }

    /// Send a packet and listen again.
    async fn send(&mut self, bytes: &[u8], power_dbm: i8) -> RadioResult<()> {
        let airtime = airtime_us(bytes.len());
        let step = usize::try_from(power_dbm - POWER_DBM.start()).unwrap_or(0);
        let Some(&(half_db, duty_cycle, slices)) = POWER.get(step) else {
            return Err(Lr2021Error::InvalidSize);
        };
        self.report.airtime_us += airtime;
        self.chip.set_chip_mode(ChipMode::StandbyXosc).await?;
        if let Some(level) = self.supply().await? {
            self.report.supply_before.add(level);
        }
        self.chip.set_pa_lf(PaLfMode::LfPaFsm, duty_cycle, slices).await?;
        self.chip.set_tx_params(half_db, RampTime::Ramp48u).await?;
        self.chip.set_lora_packet(&packet_params(bytes.len())).await?;
        self.chip.clear_tx_fifo().await?;
        self.chip.wr_tx_fifo_from(bytes).await?;
        self.chip.get_and_clear_irq().await?;
        // The radio itself stops a transmission that runs over.
        let limit_ms = airtime / 1000 + 500;
        self.chip.set_tx(limit_ms as u32 * TICKS_PER_MS).await?;
        let end = millis() + limit_ms + 100;
        while self.interrupt.is_low() && millis() < end {
            wait(1);
        }
        let interrupts = self.chip.get_and_clear_irq().await?;
        let sent = interrupts.tx_done();
        self.report.overloads += u32::from(interrupts.pa());
        if let Some(level) = self.supply().await? {
            self.report.supply_after.add(level);
        }
        self.listen().await?;
        if sent { Ok(()) } else { Err(Lr2021Error::CmdFail) }
    }

    /// Take over changed pairings. The sessions of those that stay as they are go on.
    /// Take over the pairings. Returns whether one with a bridge ended.
    fn pair(&mut self, me: DeviceId, configs: Vec<LinkConfig>) -> bool {
        let mut before = std::mem::take(&mut self.links);
        for config in configs {
            if let Some(at) = before.iter().position(|link| link.config == config) {
                self.links.push(before.swap_remove(at));
                continue;
            }
            let end = match config.role {
                Role::Bridge => Bridge::new(me, &config).map(|end| Side::Bridge(Box::new(end))),
                Role::Remote => Remote::new(me, &config).map(|end| Side::Remote(Box::new(end))),
            };
            let Some(end) = end else { continue };
            println!("Radio: {:?} with relay {}", config.role, config.peer);
            self.links.push(Link {
                report: LinkReport::new(&config),
                config,
                end,
                schedule: Schedule::default(),
                news_at: 0,
                news_wait: *NEWS_WAIT_MS.start(),
                asking: Asking::default(),
                asked: false,
            });
        }
        for link in &before {
            println!("Radio: no longer paired with relay {}", link.config.peer);
        }
        before.iter().any(|link| link.config.role == Role::Remote)
    }

    /// Take a packet that arrived unasked. Returns whether it belongs to a link.
    async fn link_packet(&mut self, d: &Device, packet: &Packet) -> RadioResult<bool> {
        self.hear_news(packet, None);
        // A remote relay has this one pairing.
        let Some(link) = self.links.first_mut() else {
            return Ok(false);
        };
        let Side::Remote(remote) = &mut link.end else {
            return Ok(is_link_packet(&packet.bytes));
        };
        if link.report.lose(&link.config) {
            return Ok(true);
        }
        let power_dbm = link.config.power_dbm;
        let address = station_address(d);
        let heard = remote.packet(&packet.bytes, packet.signal, nonce());
        let mut checked = false;
        let answers = match heard {
            // Pieces that need no answer end here as well, and so do packets for other remote relays.
            Heard::Nothing => return Ok(is_link_packet(&packet.bytes)),
            Heard::Answer(answers) => answers,
            Heard::Check(check) => {
                checked = true;
                if let Some(hears) = check.hears {
                    link.report.peer_heard = Some(hears.signal);
                    link.report.peer_heard_at = millis().saturating_sub(u64::from(hears.minutes) * 60_000);
                }
                if let Some(clock) = check.clock {
                    set_clock(d, clock);
                }
                let (held, news) = d.with(|r| {
                    let news = r.reports_checked((check.fresh, check.taken), address, utc_ms());
                    (r.records_held(&check.records), news)
                });
                link.report.reports += u32::from(check.taken);
                remote.status(held, news, vitals(), packet.signal).into_iter().collect()
            }
            Heard::Record(record) => {
                let bytes = record.len();
                let accepted = store(d, record);
                println!(
                    "Radio: record of {bytes} bytes {}",
                    if accepted { "stored" } else { "refused" }
                );
                link.report.stored += u32::from(accepted);
                let news = d.with(|r| r.reports_waiting(address, utc_ms()));
                remote.stored(accepted, news, packet.signal).into_iter().collect()
            }
            Heard::Pull => {
                let (bundle, more) = d.with(|r| r.reports_bundle(address, utc_ms()));
                remote.offer(&bundle, more)
            }
        };
        link.report.exchanges += 1;
        d.status.bridge_heard.store(true, Relaxed);
        link.report.last = Some(millis());
        link.report.state = "connected";
        link.report.hears(packet.signal);
        link.asking.heard(checked, millis());
        link.report.asking = link.asking.active();
        link.news_at = millis() + NEWS_QUIET_MS;
        link.news_wait = *NEWS_WAIT_MS.start();
        wait(ANSWER_DELAY_MS);
        for answer in answers {
            self.send(&answer, power_dbm).await?;
        }
        Ok(true)
    }

    /// Bridge: whether `packet` is news from a remote relay other than the one at `asked`, which is then checked soon.
    fn hear_news(&mut self, packet: &Packet, asked: Option<usize>) {
        for (at, link) in self.links.iter_mut().enumerate() {
            if let Side::Bridge(bridge) = &mut link.end
                && asked != Some(at)
                && bridge.unasked(&packet.bytes)
            {
                link.report.hears(packet.signal);
                link.asked = true;
                link.schedule.at(0);
            }
        }
    }

    /// Remote: knock after a start, and tell the bridge about urgent news, so that it asks before its next regular
    /// check. Or ask it for somebody who pressed BOOT; returns whether that ended without an answer.
    async fn tell_news(&mut self, d: &Device) -> RadioResult<bool> {
        let Some(link) = self.links.first_mut() else {
            return Ok(false);
        };
        let Side::Remote(remote) = &mut link.end else {
            return Ok(false);
        };
        let now = millis();
        let power_dbm = link.config.power_dbm;
        match link.asking.poll(now) {
            AskStep::Send(last) => {
                let packet = remote.call(last, nonce());
                self.send(&packet, power_dbm).await?;
                return Ok(false);
            }
            AskStep::GiveUp => {
                link.report.asking = false;
                link.report.state = "no answer";
                println!(
                    "Radio: relay {} did not answer after BOOT was pressed",
                    link.config.peer
                );
                return Ok(true);
            }
            AskStep::Nothing => (),
        }
        if link.asking.active() || now < link.news_at {
            return Ok(false);
        }
        link.news_at = now + NEWS_LOOK_MS;
        let address = station_address(d);
        let packet = match remote.knock(nonce()) {
            Some(knock) => Some(knock),
            None if d.with(|r| r.reports_urgent(address, utc_ms())) => remote.news(),
            None => None,
        };
        let Some(packet) = packet else {
            return Ok(false);
        };
        link.news_at = now + link.news_wait;
        link.news_wait = (link.news_wait * 2).min(*NEWS_WAIT_MS.end());
        self.send(&packet, power_dbm).await?;
        Ok(false)
    }

    /// BOOT was pressed: hear from every paired relay now.
    fn ask(&mut self) {
        for link in &mut self.links {
            link.report.asking = true;
            match link.end {
                Side::Bridge(_) => link.schedule.at(0),
                Side::Remote(_) => link.asking.start(millis()),
            }
        }
    }

    /// Bridge: bring one remote relay up to date, if its records changed or a check is due. Returns whether there was
    /// anything to do.
    async fn exchange(&mut self, d: &Device) -> RadioResult<bool> {
        let now = millis();
        let mut next = None;
        for (at, link) in self.links.iter().enumerate() {
            let Side::Bridge(bridge) = &link.end else {
                return Ok(false);
            };
            let revision = d.with(|r| r.remote_revision(bridge.remote()));
            let rank = link.schedule.rank(revision, now).map(|rank| (rank, at, revision));
            next = [next, rank].into_iter().flatten().min();
        }
        let Some((_, at, revision)) = next else {
            return Ok(false);
        };
        let link = &mut self.links[at];
        let Side::Bridge(bridge) = &mut link.end else {
            return Ok(false);
        };
        let remote = bridge.remote();
        let records = d.with(|r| r.remote_records(remote, seconds()));
        link.schedule.begin(now);
        bridge.begin(records, nonce());
        let asked = std::mem::take(&mut link.asked);
        let end = self.converse(d, at).await?;
        let took = millis() - now;
        let link = &mut self.links[at];
        link.schedule.finish(end, revision, millis(), link.config.interval_s);
        let (report, peer) = (&mut link.report, &link.config.peer);
        report.exchanges += 1;
        report.asking = false;
        match end {
            End::Same | End::Stored | End::Refused => {
                report.last = Some(millis());
                report.state = if end == End::Refused { "refused" } else { "in sync" };
                if end != End::Same {
                    report.stored += u32::from(end == End::Stored);
                    report.took = took;
                    println!(
                        "Radio: relay {peer} {} records after {took} ms",
                        if end == End::Stored { "stored" } else { "refused" }
                    );
                }
            }
            End::NoAnswer => {
                report.failed += 1;
                report.state = "no answer";
                warnln!("Radio: relay {peer}: no answer after {took} ms");
            }
        }
        let Side::Bridge(bridge) = &mut link.end else {
            return Ok(true);
        };
        (report.repeats, report.handshakes) = (bridge.repeats, bridge.handshakes);
        if let Some(signal) = bridge.heard.take() {
            (report.peer_heard, report.peer_heard_at) = (Some(signal), millis());
        }
        report.version = bridge.version;
        let (bundle, more) = bridge.bundle.take().unzip();
        if let Some(bundle) = &bundle {
            report.reports += 1;
            println!("Radio: relay {peer} reported {} bytes, {took} ms in all", bundle.len());
        }
        let urgent = std::mem::take(&mut bridge.urgent);
        if more == Some(true) || urgent {
            link.schedule.at(0);
        }
        link.asked |= urgent;
        let heard = report.heard.map(|signal| hopaganda_proto::managed::LinkStatus {
            bridge: d.id.parse().unwrap_or(DeviceId([0; 6])),
            rssi_dbm: signal.rssi_dbm,
            snr_quarters: signal.snr_quarters,
            remote_rssi_dbm: report.peer_heard.map(|s| s.rssi_dbm),
            remote_snr_quarters: report.peer_heard.map(|s| s.snr_quarters),
            interval_s: link.config.interval_s,
        });
        let exchange = Exchange {
            end,
            vitals: bridge.vitals,
            heard,
            asked,
            bundle,
        };
        d.with(|r| r.remote_heard(remote, exchange, seconds(), utc_ms()));
        Ok(true)
    }

    /// Send and listen as the bridge's end of link `at` says, until the exchange is over.
    async fn converse(&mut self, d: &Device, at: usize) -> RadioResult<End> {
        loop {
            let power_dbm = self.links[at].config.power_dbm;
            let clock = utc_ms().map(|utc_ms| Clock {
                utc_ms,
                offset_min: d.with(|r| r.offset_min(utc_ms)),
            });
            let report = &self.links[at].report;
            let hears = report.heard.map(|signal| Aged {
                signal,
                minutes: (millis().saturating_sub(report.heard_at) / 60_000)
                    .try_into()
                    .unwrap_or(u8::MAX),
            });
            let Side::Bridge(bridge) = &mut self.links[at].end else {
                return Ok(End::NoAnswer);
            };
            bridge.hears = hears;
            match bridge.step(clock) {
                Step::Done(end) => return Ok(end),
                Step::Send(packet) => self.send(&packet, power_dbm).await?,
                Step::Listen(ms) => {
                    let end = millis() + ms;
                    loop {
                        let left = end.saturating_sub(millis());
                        let packet = if left > 0 { self.receive(left).await? } else { None };
                        let link = &mut self.links[at];
                        let Side::Bridge(bridge) = &mut link.end else {
                            return Ok(End::NoAnswer);
                        };
                        match packet {
                            Some(packet) => {
                                if !link.report.lose(&link.config) && bridge.packet(&packet.bytes) {
                                    link.report.hears(packet.signal);
                                    break;
                                }
                                self.hear_news(&packet, Some(at));
                            }
                            None if millis() >= end => {
                                bridge.timeout();
                                warnln!("Radio: no answer from relay {} within {ms} ms", link.config.peer);
                                break;
                            }
                            None => (),
                        }
                    }
                }
            }
        }
    }

    fn publish(&mut self, d: &Device, state: &'static str) {
        self.report.state = state;
        self.report.links = self.links.iter().map(|link| link.report.clone()).collect();
        self.report.stack = unsafe { sys::uxTaskGetStackHighWaterMark(std::ptr::null_mut()) } as u32;
        *d.status.radio.lock().unwrap_or_else(|e| e.into_inner()) = self.report.clone();
    }
}

/// Remote: go by the bridge's clock unless an NTP server set this one lately.
fn set_clock(d: &Device, clock: Clock) {
    /// NTP servers are asked every hour.
    const NTP_LASTS_S: u64 = 3 * 3600;
    /// Leave smaller differences alone.
    const TOLERANCE_MS: u64 = 1000;
    d.with(|r| r.bridge_offset_min = clock.offset_min);
    let ntp_at = u64::from(d.status.ntp_at.load(Relaxed));
    let off_ms = utc_ms().map(|now| now.abs_diff(clock.utc_ms));
    if ntp_at > 0 && seconds() - ntp_at < NTP_LASTS_S || off_ms.is_some_and(|off| off < TOLERANCE_MS) {
        return;
    }
    let time = sys::timeval {
        tv_sec: (clock.utc_ms / 1000) as _,
        tv_usec: (clock.utc_ms % 1000 * 1000) as _,
    };
    if unsafe { sys::settimeofday(&time, std::ptr::null()) } == 0 {
        match off_ms {
            Some(off) => println!("Clock: {off} ms off, set by the bridge"),
            None => println!("Clock: set by the bridge"),
        }
    }
}

/// The relay's IPv4 address on its own Wi-Fi, if it has any.
fn station_address(d: &Device) -> Option<std::net::Ipv4Addr> {
    match *d.status.address.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(std::net::IpAddr::V4(address)) => Some(address),
        _ => None,
    }
}

fn vitals() -> Vitals {
    let kib = |bytes: usize| u16::try_from(bytes / 1024).unwrap_or(u16::MAX);
    unsafe {
        Vitals {
            uptime_s: seconds() as u32,
            heap_free: kib(sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL)),
            heap_min: kib(sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_INTERNAL)),
            psram_free: kib(sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM)),
        }
    }
}

fn nonce() -> Nonce {
    let mut nonce = Nonce::default();
    unsafe { sys::esp_fill_random(nonce.as_mut_ptr().cast(), nonce.len()) };
    nonce
}

/// Have the main task store a record and wait for it. Returns whether it was accepted.
fn store(d: &Device, record: Vec<u8>) -> bool {
    let inbox = || d.status.radio_inbox.lock().unwrap_or_else(|e| e.into_inner());
    *inbox() = Inbox::Record(record);
    let end = millis() + 5000;
    while millis() < end {
        wait(5);
        let mut inbox = inbox();
        if let Inbox::Stored(accepted) = *inbox {
            *inbox = Inbox::Empty;
            return accepted;
        }
    }
    *inbox() = Inbox::Empty;
    false
}

fn run(d: &Device, mut radio: Radio, commands: &Receiver<RadioTest>) {
    let Ok(id) = d.id.parse() else {
        return fail(d, "No device ID");
    };
    loop {
        rest(d, &mut radio);
        // Setting up can fail once in a while, so try until it works. The board task resets the chip meanwhile.
        match block_on(configure(&mut radio.chip)) {
            Ok(firmware) => radio.report.firmware = firmware,
            Err(e) => {
                fail(d, &format!("{e:#}; trying again"));
                radio.report.restarts += 1;
                d.status.radio_reset.store(true, Relaxed);
                wait(2000);
                continue;
            }
        }
        println!("Radio: listening on {FREQUENCY_HZ} Hz");
        let error = match block_on(serve(d, &mut radio, commands, id)) {
            Ok(Left::Restart) => "Restart asked for".into(),
            Ok(Left::Rest) => continue,
            Ok(Left::End) => return,
            Err(e) => format!("{e:?}"),
        };
        // Writing flash stalls this task for longer than the driver waits for some answers, so errors do happen: set
        // the chip up again, which also ends whatever it was doing.
        fail(d, &format!("{error}; setting it up again"));
        // Whatever was under way starts over.
        for link in &mut radio.links {
            link.schedule.at(0);
        }
        radio.report.restarts += 1;
        // The board task resets the chip within this second.
        d.status.radio_reset.store(true, Relaxed);
        wait(1000);
    }
}

/// Wait while nobody wants the radio, with it in reset.
fn rest(d: &Device, radio: &mut Radio) {
    if d.status.radio_wanted.load(Relaxed) {
        return;
    }
    println!("Radio: off");
    d.status.radio_rest.store(true, Relaxed);
    radio.publish(d, "off");
    while !d.status.radio_wanted.load(Relaxed) {
        wait(200);
    }
    // The board task releases it within this second.
    d.status.radio_reset.store(true, Relaxed);
    wait(1000);
}

/// Why the radio stopped listening.
enum Left {
    Restart,
    Rest,
    End,
}

/// Listen, answer and test.
async fn serve(d: &Device, radio: &mut Radio, commands: &Receiver<RadioTest>, me: DeviceId) -> RadioResult<Left> {
    let DeviceId([.., a, b, c]) = me;
    let id = [a, b, c];
    let mut reported = 0;
    radio.listen().await?;
    loop {
        match commands.try_recv() {
            Ok(RadioTest::Respond { on, power_dbm }) => {
                radio.respond = on.then_some(power_dbm);
                radio.reset_supply();
                println!("Radio: answering tests {}", if on { "on" } else { "off" });
                reported = 0;
            }
            Ok(RadioTest::Send {
                sizes,
                count,
                power_dbm,
            }) => {
                radio.reset_supply();
                measure(d, radio, id, (&sizes, count, power_dbm)).await?;
                reported = 0;
            }
            Ok(RadioTest::Restart) => return Ok(Left::Restart),
            Err(TryRecvError::Empty) => (),
            Err(TryRecvError::Disconnected) => return Ok(Left::End),
        }
        if !d.status.radio_wanted.load(Relaxed) {
            return Ok(Left::Rest);
        }
        if d.status.radio_ask.swap(false, Relaxed) {
            radio.ask();
            radio.publish(d, "listening");
        }
        let links = d.status.radio_links.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(links) = links {
            if radio.pair(me, links) {
                d.status.bridge_heard.store(false, Relaxed);
            }
            d.status.pairing_changed.store(true, Relaxed);
            reported = 0;
        }
        if let Some(packet) = radio.receive(IDLE_MS).await? {
            radio.levels.clear();
            let (rssi, snr) = (packet.signal.rssi_dbm, f32::from(packet.signal.snr_quarters) / 4.0);
            match TestPacket::decode(&packet.bytes) {
                _ if is_pairing_packet(&packet.bytes) => {
                    let now = millis();
                    if let Some(answer) = d.with(|r| r.radio_pairing_packet(&packet.bytes, rssi, now)) {
                        wait(ANSWER_DELAY_MS);
                        radio.send(&answer, *POWER_DBM.end()).await?;
                    }
                }
                Some(question) if question.answer.is_none() => {
                    let from = question.from.map(|b| format!("{b:02x}")).concat();
                    println!(
                        "Radio: test {:04x}/{} from {from}, {} bytes, {rssi} dBm, SNR {snr} dB",
                        question.run,
                        question.sequence,
                        packet.bytes.len()
                    );
                    if let Some(power_dbm) = radio.respond {
                        wait(ANSWER_DELAY_MS);
                        let answer = TestPacket {
                            from: id,
                            answer: Some(packet.signal),
                            ..question
                        };
                        radio.send(&answer.encode(TestPacket::LEN), power_dbm).await?;
                    }
                }
                _ if radio.link_packet(d, &packet).await? => reported = 0,
                _ => println!(
                    "Radio: other packet, {} bytes, {rssi} dBm, SNR {snr} dB",
                    packet.bytes.len()
                ),
            }
        } else {
            radio
                .levels
                .push_back(f32::from(radio.chip.get_rssi_inst().await?) / -2.0);
            if radio.levels.len() > PACKET_LEVELS
                && let Some(noise) = radio.levels.pop_front()
            {
                radio.report.noise.add(noise);
            }
        }
        if let Some(packet) = d.with(|r| r.radio_pairing_poll(millis())) {
            radio.send(&packet, *POWER_DBM.end()).await?;
        }
        // The other relay waits for the next step of the pairing.
        if d.with(|r| r.radio_pairing_busy()) {
            continue;
        }
        if radio.exchange(d).await? {
            reported = 0;
        }
        if radio.tell_news(d).await? {
            reported = 0;
        }
        if millis() >= reported + 5000 || reported == 0 {
            reported = millis();
            let state = if radio.respond.is_some() {
                "answering"
            } else {
                "listening"
            };
            radio.publish(d, state);
        }
    }
}

/// Send `count` packets of each size, wait for the answers and keep the results in the report.
async fn measure(
    d: &Device,
    radio: &mut Radio,
    id: [u8; 3],
    (sizes, count, power_dbm): (&[u8], u16, i8),
) -> RadioResult<()> {
    let run = unsafe { sys::esp_random() } as u16;
    println!("Radio: test {run:04x}, sizes {sizes:?}, {count} each at {power_dbm} dBm");
    let mut results: Vec<Outcome> = Vec::with_capacity(sizes.len());
    let mut sequence = 0;
    for &size in sizes {
        let len = usize::from(size);
        let mut outcome = Outcome {
            size,
            ..Outcome::default()
        };
        for _ in 0..count {
            sequence += 1;
            let question = TestPacket {
                from: id,
                run,
                sequence,
                answer: None,
            };
            let began = millis();
            radio.send(&question.encode(len), power_dbm).await?;
            outcome.sent += 1;
            let end = millis() + ANSWER_DELAY_MS + airtime_us(TestPacket::LEN) / 1000 + 400;
            while let Some(left) = end.checked_sub(millis()).filter(|&left| left > 0) {
                let Some(packet) = radio.receive(left).await? else {
                    continue;
                };
                if let Some(answer) = TestPacket::decode(&packet.bytes)
                    && let Some(there) = answer.answer
                    && (answer.run, answer.sequence) == (run, sequence)
                {
                    outcome.answered += 1;
                    outcome.round_trip.add((millis() - began) as f32);
                    for (ranges, signal) in [(&mut outcome.there, there), (&mut outcome.back, packet.signal)] {
                        ranges[0].add(signal.rssi_dbm.into());
                        ranges[1].add(f32::from(signal.snr_quarters) / 4.0);
                    }
                    break;
                }
            }
            let mut all = results.clone();
            all.push(outcome.clone());
            radio.report.test = Some(Test {
                run,
                power_dbm,
                results: all,
            });
            radio.publish(d, "testing");
        }
        println!(
            "Radio: test {run:04x}, {size} bytes: {} of {} answered",
            outcome.answered, outcome.sent
        );
        results.push(outcome);
    }
    println!("Radio: test {run:04x} finished");
    Ok(())
}
