//! Kadrs Originals v1: deliberately simple, original procedural sounds.
//!
//! The recipes use signed integer PCM, unsigned fixed-point phase, and a
//! seeded xorshift noise source. They use no samples, borrowed recordings,
//! oscillator tables, external programs, or floating-point math.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const FRAME_BYTES: u16 = CHANNELS * 2;
const Q: i32 = 32_768;
const MAX_MS: u64 = 5_000;
const MAX_BYTES: usize = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundId {
    Signal,
    PulseLoop,
    AirRise,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoundInfo {
    pub id: SoundId,
    pub slug: &'static str,
    pub filename: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub duration_ms: u64,
    pub seed: u64,
    pub recipe: &'static str,
}

impl SoundId {
    pub const ALL: [Self; 3] = [Self::Signal, Self::PulseLoop, Self::AirRise];
}

impl SoundInfo {
    pub const fn file_name(&self) -> &'static str {
        self.filename
    }
}

pub const SOUNDS: [SoundInfo; 3] = [
    SoundInfo {
        id: SoundId::Signal,
        slug: "signal",
        filename: "kadrs-originals-v1-signal.wav",
        title: "Signal",
        description: "Короткий мягкий сигнал с металлическим послезвучием.",
        duration_ms: 750,
        seed: 0x7e2a_0c97_5391_b6df,
        recipe: "kadrs-v1: q15 struck partials 437/653/1093/1403 Hz; seeded short air transient; independent stereo balance",
    },
    SoundInfo {
        id: SoundId::PulseLoop,
        slug: "pulse-loop",
        filename: "kadrs-originals-v1-pulse-loop.wav",
        title: "Pulse Loop",
        description: "Два такта электронных ударных и баса, 120 BPM. Можно повторять встык.",
        duration_ms: 4_000,
        seed: 0xa57c_91e2_b708_6d3f,
        recipe: "kadrs-v1: q15 120 BPM 8-beat synthesized kicks, noise claps and hats, offset low percussion; zero endpoints",
    },
    SoundInfo {
        id: SoundId::AirRise,
        slug: "air-rise",
        filename: "kadrs-originals-v1-air-rise.wav",
        title: "Air Rise",
        description: "Воздушный шумовой подъём со стереодвижением и мягким концом.",
        duration_ms: 1_800,
        seed: 0x4bd6_219a_f87c_50e3,
        recipe: "kadrs-v1: q15 seeded dual-band noise sweep, quadratic rising phase, stereo pan and tail ramp",
    },
];

pub fn sound_info(id: SoundId) -> &'static SoundInfo {
    &SOUNDS[sound_index(id)]
}

const fn sound_index(id: SoundId) -> usize {
    match id {
        SoundId::Signal => 0,
        SoundId::PulseLoop => 1,
        SoundId::AirRise => 2,
    }
}

/// Generate a self-contained, little-endian 48 kHz stereo PCM16 RIFF/WAVE.
/// All PCM arithmetic, oscillator phase, and WAV headers are reproducible.
pub fn wav_bytes(id: SoundId) -> Result<Vec<u8>> {
    let info = sound_info(id);
    ensure!(
        (1..=MAX_MS).contains(&info.duration_ms),
        "Invalid catalog sound duration"
    );
    let frames = u32::try_from(info.duration_ms * u64::from(RATE / 1_000))?;
    let data_bytes = frames
        .checked_mul(u32::from(FRAME_BYTES))
        .context("Catalog PCM size overflow")?;
    let total = 44 + usize::try_from(data_bytes)?;
    ensure!(
        total <= MAX_BYTES,
        "Original sound exceeds its WAV byte budget"
    );
    let mut wav = Vec::new();
    wav.try_reserve_exact(total)
        .context("Cannot allocate the catalog WAV")?;
    wav.extend(b"RIFF");
    wav.extend((36 + data_bytes).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(CHANNELS.to_le_bytes());
    wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * u32::from(FRAME_BYTES)).to_le_bytes());
    wav.extend(FRAME_BYTES.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data_bytes.to_le_bytes());
    let mut synth = Synth::new(info.seed);
    for i in 0..frames {
        let sample = match id {
            SoundId::Signal => synth.signal(i),
            SoundId::PulseLoop => synth.pulse(i),
            SoundId::AirRise => synth.rise(i, frames),
        };
        for channel in sample {
            let channel = i16::try_from(channel)
                .context("Catalog recipe produced an out-of-range PCM sample")?;
            wav.extend(channel.to_le_bytes());
        }
    }
    debug_assert_eq!(wav.len(), total);
    Ok(wav)
}

struct Synth {
    rng: u64,
    fast: i32,
    slow: i32,
    kick: u32,
    air: u32,
}

impl Synth {
    fn new(seed: u64) -> Self {
        Self {
            rng: seed,
            fast: 0,
            slow: 0,
            kick: 0,
            air: 0,
        }
    }

    fn noise(&mut self) -> i32 {
        // Xorshift64*; the seed and constants are part of the v1 recipe.
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        let sample = (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 48) as u16;
        i32::from(sample) - Q
    }

    fn signal(&mut self, n: u32) -> [i32; 2] {
        let mut mix = [0; 2];
        for (freq, duration, attack, left, right) in [
            (437_000, 35_600, 376, 8_100, 8_700),
            (653_000, 26_800, 454, 4_700, 3_900),
            (1_093_000, 20_000, 248, 2_500, 3_350),
            (1_403_000, 11_400, 168, 1_650, 950),
        ] {
            let g = transient(n, duration, attack);
            pan(&mut mix, mul(tone(n, freq), g), left, right);
        }
        let noise = self.noise();
        self.fast += mul(noise - self.fast, 8_192);
        let air = mul(noise - self.fast, transient(n, 2_480, 194));
        pan(&mut mix, air, 1_300, 930);
        mix
    }

    fn pulse(&mut self, n: u32) -> [i32; 2] {
        let beat = (n / 24_000) as usize;
        let step = n % 24_000;
        let mut mix = [0; 2];
        let noise = self.noise();
        self.fast += mul(noise - self.fast, 5_900);
        self.slow += mul(noise - self.slow, 1_700);

        if step == 0 {
            self.kick = 0;
        }
        let sweep = ramp(2_900_u32.saturating_sub(step), 2_900);
        let kick_freq = 42_500 + mul(140_000, mul(sweep, sweep)) as u32;
        let kick = mul(sine(self.kick), transient(step, 10_400, 152));
        self.kick = self.kick.wrapping_add(increment(kick_freq));
        let accents = [11_900, 10_100, 10_700, 9_700, 11_500, 10_150, 10_900, 9_600];
        pan(&mut mix, kick, accents[beat], accents[beat]);

        let snap = mul(noise - self.fast, transient(step, 1_020, 78));
        pan(&mut mix, snap, 720, 650);

        if beat % 2 == 1 {
            let short = |start| {
                step.checked_sub(start)
                    .map_or(0, |t| transient(t, 6_240, 106))
            };
            let stack = (short(0) + short(522) / 2 + short(1_092) / 4).min(Q);
            let band = (self.fast - self.slow) + (noise - self.fast) / 3;
            pan(&mut mix, mul(band, stack), 5_800, 6_400);
        }

        let hat1 = step
            .checked_sub(11_760)
            .map_or(0, |t| transient(t, 3_840, 88));
        let hat2 = if matches!(beat, 1 | 3 | 4 | 7) {
            step.checked_sub(17_550)
                .map_or(0, |t| transient(t, 2_640, 72))
                / 2
        } else {
            0
        };
        let hat = mul(noise - self.fast, (hat1 + hat2).min(Q));
        if beat % 2 == 0 {
            pan(&mut mix, hat, 3_400, 1_450);
        } else {
            pan(&mut mix, hat, 1_250, 3_600);
        }

        let low_pitches = [
            55_000, 55_000, 61_200, 55_000, 48_900, 55_000, 61_200, 48_900,
        ];
        let note = low_pitches[beat];
        let bass = |at, duration, gain| {
            step.checked_sub(at).map_or(0, |t| {
                let sine = tone(t, note);
                let body = sine + tone(t, note * 2) / 5 + tone(t, note * 3) / 10;
                mul(mul(body, transient(t, duration, 288)), gain)
            })
        };
        let mut low = bass(if beat % 2 == 0 { 3_060 } else { 4_680 }, 7_100, 4_850);
        if matches!(beat, 0 | 2 | 5 | 7) {
            low += bass(14_880, 5_200, 3_300);
        }
        mix[0] += low;
        mix[1] += low;
        mix
    }

    fn rise(&mut self, n: u32, length: u32) -> [i32; 2] {
        let mut mix = [0; 2];
        let t = ramp(n, length - 1);
        let t2 = mul(t, t);
        let noise = self.noise();
        self.fast += mul(noise - self.fast, 400 + mul(23_000, t2));
        self.slow += mul(noise - self.slow, 215 + mul(3_200, t));
        let band = self.fast - self.slow;
        let fizz = mul(noise - self.fast, mul(9_000, t2));
        let tail = ramp(length - 1 - n, 4_800);
        let shape = mul(t2, tail);
        let harmonic = sine(self.air);
        self.air = self
            .air
            .wrapping_add(increment(256_000 + mul(1_188_000, t2) as u32));
        let pan_amount = tone(n, 1_140);
        let air = mul(band + fizz, shape);
        pan(
            &mut mix,
            air,
            11_900 + mul(3_200, pan_amount),
            11_900 - mul(3_200, pan_amount),
        );
        pan(&mut mix, mul(harmonic, shape), 3_700, 4_100);
        mix
    }
}

fn ramp(n: u32, length: u32) -> i32 {
    ((u64::from(n.min(length)) * Q as u64) / u64::from(length)) as i32
}

fn transient(n: u32, length: u32, attack: u32) -> i32 {
    if n >= length {
        return 0;
    }
    let down = ramp(length - 1 - n, length - 1 - attack);
    mul(ramp(n, attack), mul(down, down))
}

fn mul(x: i32, gain_q15: i32) -> i32 {
    ((i64::from(x) * i64::from(gain_q15)) / i64::from(Q)) as i32
}

fn pan(mix: &mut [i32; 2], value: i32, left: i32, right: i32) {
    mix[0] += mul(value, left);
    mix[1] += mul(value, right);
}

fn increment(millihz: u32) -> u32 {
    ((u64::from(millihz) << 32) / (u64::from(RATE) * 1_000)) as u32
}

fn tone(n: u32, millihz: u32) -> i32 {
    sine(n.wrapping_mul(increment(millihz)))
}

fn sine(phase: u32) -> i32 {
    // Bhaskara's half-wave rational approximation. Quantize the phase
    // identically on every target and apply the other half's sign.
    const S: u64 = 65_536;
    let x = u64::from((phase & 0x7fff_ffff) >> 15);
    let area = x * (S - x);
    let y = ((16 * area * (Q - 1) as u64) / (5 * S * S - 4 * area)) as i32;
    if phase & 0x8000_0000 == 0 {
        y
    } else {
        -y
    }
}
