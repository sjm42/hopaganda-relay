// SPDX-License-Identifier: MIT
//! The portable half of the LoRa link test: radio settings, packet airtime and the test packets.
use super::*;

/// The settings the Finnish Meshtastic community calls EdgeFastLow: a 62.5 kHz channel at the lower edge of the
/// European 869.4–869.65 MHz band, away from the electricity meters heard around 869.525 MHz.
pub const FREQUENCY_HZ: u32 = 869_431_250;
pub const BANDWIDTH_HZ: u32 = 62_500;
pub const SPREADING_FACTOR: u32 = 8;
/// 4/8: eight coded bits for every four.
pub const CODING_RATE: u32 = 8;
pub const PREAMBLE_SYMBOLS: u16 = 16;
/// Not LoRaWAN's 0x34, Meshtastic's 0x2b or the private default 0x12, so their packets are mostly ignored.
pub const SYNC_WORD: u8 = 0x48;
pub const MAX_PACKET: usize = 255;
/// The radio's range below its maximum, which is also the default. The band allows 500 mW (27 dBm) ERP.
pub const POWER_DBM: std::ops::RangeInclusive<i8> = -10..=22;

/// Time on air of a packet of `len` bytes with an explicit header and a CRC, in microseconds (Semtech AN1200.13).
/// At these settings a symbol lasts 4.1 ms, so no low data rate optimization.
pub fn airtime_us(len: usize) -> u64 {
    let symbol_us = (1_000_000u64 << SPREADING_FACTOR) / u64::from(BANDWIDTH_HZ);
    let bits = (8 * len as u64 + 28 + 16).saturating_sub(4 * u64::from(SPREADING_FACTOR));
    let payload = 8 + bits.div_ceil(4 * u64::from(SPREADING_FACTOR)) * u64::from(CODING_RATE);
    (u64::from(PREAMBLE_SYMBOLS) + payload) * symbol_us + symbol_us * 17 / 4
}

/// A development link test over LoRa.
#[derive(PartialEq, Debug, Clone)]
pub enum RadioTest {
    /// Answer the other relay's test packets, or stop answering. Off after a restart.
    Respond { on: bool, power_dbm: i8 },
    /// Reset the radio and set it up again.
    Restart,
    /// Send `count` packets of each size and wait for an answer to each.
    Send { sizes: Vec<u8>, count: u16, power_dbm: i8 },
}

impl RadioTest {
    /// Parse `{"respond":true,"power_dbm":22}` or `{"sizes":[32,128],"count":10,"power_dbm":22}`; full power by
    /// default. Or `{"restart":true}`.
    pub fn parse(body: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Body {
            restart: Option<bool>,
            respond: Option<bool>,
            sizes: Option<Vec<u8>>,
            count: Option<u16>,
            power_dbm: Option<i8>,
        }
        let b: Body = serde_json::from_slice(body)?;
        let power_dbm = b.power_dbm.unwrap_or(*POWER_DBM.end());
        if !POWER_DBM.contains(&power_dbm) {
            return Err(Error::Settings);
        }
        if b.restart.is_some() {
            let alone = b.restart == Some(true) && b.respond.is_none() && b.sizes.is_none() && b.count.is_none();
            return if alone {
                Ok(RadioTest::Restart)
            } else {
                Err(Error::Settings)
            };
        }
        match (b.respond, b.sizes, b.count.unwrap_or(10)) {
            (Some(on), None, _) if b.count.is_none() => Ok(RadioTest::Respond { on, power_dbm }),
            (None, Some(sizes), count)
                if (1..=8).contains(&sizes.len())
                    && sizes.iter().all(|&size| usize::from(size) >= TestPacket::LEN)
                    && (1..=100).contains(&count) =>
            {
                Ok(RadioTest::Send {
                    sizes,
                    count,
                    power_dbm,
                })
            }
            _ => Err(Error::Settings),
        }
    }
}

/// How a packet arrived.
#[derive(PartialEq, Debug, Copy, Clone, Default)]
pub struct Signal {
    pub rssi_dbm: i16,
    /// In quarters of a decibel, as the radio reports it.
    pub snr_quarters: i8,
}

impl Signal {
    pub fn snr_db(self) -> f32 {
        f32::from(self.snr_quarters) / 4.0
    }
}

/// How the link to another relay is doing, for the OLED.
#[derive(PartialEq, Debug, Copy, Clone)]
pub enum LinkState {
    /// Nothing heard since the start.
    Waiting,
    Asking,
    Answers,
    Silent,
}

/// `now`, `5 min`, `3 h` or `9 d`.
fn age(seconds: u64) -> String {
    match seconds {
        0..60 => "now".into(),
        60..3600 => format!("{} min", seconds / 60),
        3600..86_400 => format!("{} h", seconds / 3600),
        _ => format!("{} d", (seconds / 86_400).min(99)),
    }
}

/// What a remote relay's OLED shows about its bridge, three lines of 21 characters at most: how it hears the bridge and
/// how the bridge hears it, each with its age in seconds.
pub fn remote_link_lines(
    state: LinkState,
    bridge: &str,
    here: Option<(Signal, u64)>,
    home: Option<(Signal, u64)>,
) -> String {
    let Some(here) = here else {
        return match state {
            LinkState::Asking => format!("Asking {bridge}"),
            LinkState::Silent => format!("No answer: {bridge}"),
            _ => format!("Looking for {bridge}"),
        };
    };
    let title = match state {
        LinkState::Asking => "Asking...".into(),
        LinkState::Silent => "No answer".into(),
        _ => format!("LoRa {bridge}"),
    };
    let mut lines = format!("{title:<11}  dBm  SNR");
    for (name, value) in [("Here", Some(here)), ("Home", home)] {
        if let Some((signal, seconds)) = value {
            let name = format!("{name} {}", age(seconds));
            lines += &format!("\n{name:<11}{:>5}{:>5.0}", signal.rssi_dbm, signal.snr_db());
        }
    }
    lines
}

/// What a bridge's OLED shows about its remote relays, one line.
pub fn bridge_link_line(links: &[(LinkState, Option<Signal>)]) -> Option<String> {
    let asking = links.iter().any(|(state, _)| *state == LinkState::Asking);
    let answers = links.iter().filter(|(state, _)| *state == LinkState::Answers).count();
    Some(match links {
        [] => return None,
        _ if asking => "LoRa asking...".into(),
        [(LinkState::Answers, Some(signal))] => {
            format!("LoRa {} dBm {:.0} dB", signal.rssi_dbm, signal.snr_db())
        }
        [(LinkState::Silent, _)] => "LoRa no answer".into(),
        [_] => "LoRa waiting".into(),
        _ => format!("LoRa {answers} of {}", links.len()),
    })
}

/// One link test packet, padded with a known pattern to the size under test. Unauthenticated: it carries nothing but
/// the measurement.
#[derive(PartialEq, Debug, Copy, Clone)]
pub struct TestPacket {
    /// The last three bytes of the sender's device ID.
    pub from: [u8; 3],
    pub run: u16,
    pub sequence: u16,
    /// In an answer, how the question arrived.
    pub answer: Option<Signal>,
}

impl TestPacket {
    const MAGIC: [u8; 4] = *b"HpT1";
    pub const LEN: usize = 15;

    /// The packet in `len` bytes, at least [`Self::LEN`].
    pub fn encode(&self, len: usize) -> Vec<u8> {
        let signal = self.answer.unwrap_or_default();
        let mut out = Vec::with_capacity(len.max(Self::LEN));
        out.extend(Self::MAGIC);
        out.push(self.answer.is_some() as u8);
        out.extend(self.from);
        out.extend(self.run.to_le_bytes());
        out.extend(self.sequence.to_le_bytes());
        out.extend(signal.rssi_dbm.to_le_bytes());
        out.push(signal.snr_quarters as u8);
        out.extend((Self::LEN..len).map(|i| i as u8));
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (head, padding) = bytes.split_first_chunk::<{ Self::LEN }>()?;
        let &[m0, m1, m2, m3, kind, f0, f1, f2, r0, r1, s0, s1, p0, p1, snr] = head;
        let intact = padding.iter().zip(Self::LEN..).all(|(&byte, i)| byte == i as u8);
        if [m0, m1, m2, m3] != Self::MAGIC || kind > 1 || !intact {
            return None;
        }
        Some(TestPacket {
            from: [f0, f1, f2],
            run: u16::from_le_bytes([r0, r1]),
            sequence: u16::from_le_bytes([s0, s1]),
            answer: (kind == 1).then_some(Signal {
                rssi_dbm: i16::from_le_bytes([p0, p1]),
                snr_quarters: snr as i8,
            }),
        })
    }
}
