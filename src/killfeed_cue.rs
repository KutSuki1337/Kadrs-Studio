//! Fixed-position, example-assisted grayscale HUD cue matching.
//!
//! This deliberately does not recognize text, kills, or a stack of notices.
//! One crisp appearance at the authored scale can match more than one visual
//! context (e.g. game/menu HUDs). The score is a template fit, not probability.

use crate::{
    killfeed_source::{self, SourceWitness, Stamp, HEIGHT, MAX_FRAMES, WIDTH},
    media::MediaTools,
    model::Media,
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

const FRAME_BYTES: usize = WIDTH as usize * HEIGHT as usize;
const REF_MIN_SIDE: u32 = 8;
const REF_MAX_WIDTH: u32 = 192;
const REF_MAX_HEIGHT: u32 = 80;
const TILE_SIDE: usize = 4;
const TILES: usize = TILE_SIDE * TILE_SIDE;
const PER_TILE: usize = 24;
const ORIENTATION_PER_TILE: usize = 12;
const MAX_EVENTS: usize = 128;
const MAX_NEIGHBOR_MS: u32 = 150;
const ARM_MS: u32 = 65;
const MATCH_MS: u32 = 50;
const MATCH_COUNT: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Roi {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Roi {
    pub fn validate(self) -> Result<()> {
        ensure!(
            (REF_MIN_SIDE..=REF_MAX_WIDTH).contains(&self.width)
                && (REF_MIN_SIDE..=REF_MAX_HEIGHT).contains(&self.height)
                && self.x <= WIDTH - self.width
                && self.y <= HEIGHT - self.height,
            "Область подсказки должна быть внутри кадра 480×270 и иметь размер от 8×8 до 192×80"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CueConfig {
    pub roi: Roi,
    pub absent: u32,
    pub present: u32,
    pub begin: u32,
    pub end: u32,
}

impl CueConfig {
    pub fn validate(self) -> Result<()> {
        self.roi.validate()?;
        ensure!(
            self.begin < self.end && self.end <= MAX_FRAMES,
            "Нужен непустой диапазон кадров с концом не далее {MAX_FRAMES}"
        );
        ensure!(
            self.absent < MAX_FRAMES && self.present < MAX_FRAMES && self.absent != self.present,
            "Выберите два разных кадра-образца в пределах первых {MAX_FRAMES} кадров"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detection {
    pub onset: Stamp,
    /// Relative template similarity in 0..=1000, not probability.
    pub score: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CueResult {
    pub events: Vec<Detection>,
    /// Original zero-based ordinals scanned, without invented frame positions.
    pub stamps: Vec<Stamp>,
    /// Inconclusive frames in the requested window, including abandoned or
    /// already-active appearances. An event beyond the cap is not reported.
    pub uncertain: u32,
}

/// Read two physical training pictures and stream the original prefix. Only
/// the selected half-open range drives the detector state; earlier pictures
/// cannot arm it. A reference later in the source is permitted but does not
/// extend this result's editable timestamp table.
pub fn analyze_cue(
    tools: &MediaTools,
    media: &Media,
    config: CueConfig,
    cancel: &AtomicBool,
) -> Result<CueResult> {
    config.validate()?;
    check_cancel(cancel)?;
    let source = SourceWitness::capture(media)?;
    let absent = killfeed_source::inspect_frame(tools, media, config.absent, cancel)
        .context("Не удалось прочитать образец без подсказки")?;
    check_cancel(cancel)?;
    source.revalidate(media)?;
    let present = killfeed_source::inspect_frame(tools, media, config.present, cancel)
        .context("Не удалось прочитать образец с подсказкой")?;
    check_cancel(cancel)?;
    source.revalidate(media)?;

    ensure!(
        absent.stamp.ordinal == config.absent && present.stamp.ordinal == config.present,
        "Кадры-образцы не совпали с выбранными номерами"
    );
    let (a, b) = if config.absent < config.present {
        (absent.stamp, present.stamp)
    } else {
        (present.stamp, absent.stamp)
    };
    validate_stamp(a, a.ordinal, None)?;
    validate_stamp(b, b.ordinal, Some(a))?;
    let template = Template::train(config.roi, &absent.gray, &present.gray, cancel)?;
    // No original picture or cropped series is retained during the scan.
    drop(absent.gray);
    drop(present.gray);

    let mut stamps = Vec::new();
    stamps.try_reserve_exact(config.end as usize)?;
    let mut tracker = Tracker::new()?;
    let count = killfeed_source::scan_frames(tools, media, config.end, cancel, |stamp, gray| {
        check_cancel(cancel)?;
        let ordinal = stamps.len() as u32;
        ensure!(
            ordinal < config.end && gray.len() == FRAME_BYTES,
            "Декодер вернул кадр вне ограниченного диапазона или неверного размера"
        );
        let prev = stamps.last().copied();
        validate_stamp(stamp, ordinal, prev)?;
        ensure!(
            (stamp.num, stamp.den) == (a.num, a.den)
                && (ordinal != a.ordinal || stamp == a)
                && (ordinal != b.ordinal || stamp == b),
            "PTS повторно прочитанного исходника не совпали с образцами"
        );
        if ordinal >= config.begin {
            tracker.observe(stamp, template.classify(gray));
        }
        stamps.push(stamp);
        Ok(())
    })?;
    check_cancel(cancel)?;
    source.revalidate(media)?;
    ensure!(
        count as usize == stamps.len() && config.begin < count,
        "В выбранной части исходника нет декодированных кадров"
    );
    tracker.finish();
    Ok(CueResult {
        events: tracker.events,
        stamps,
        uncertain: tracker.uncertain,
    })
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Анализ подсказки отменён");
    Ok(())
}

fn validate_stamp(stamp: Stamp, ordinal: u32, prev: Option<Stamp>) -> Result<()> {
    ensure!(
        stamp.ordinal == ordinal
            && stamp.pts >= 0
            && (ordinal != 0 || stamp.pts == 0)
            && stamp.num > 0
            && stamp.den > 0
            && prev
                .is_none_or(|p| { stamp.pts > p.pts && (stamp.num, stamp.den) == (p.num, p.den) }),
        "В исходнике нет единой возрастающей шкалы фактических PTS"
    );
    Ok(())
}

// The caller has already checked positive, fixed timebase and strictly
// increasing nonnegative PTS. Keep the comparison rational: two neighboring
// timestamps on the opposite sides of a millisecond don't become one.
fn compare_elapsed(later: Stamp, earlier: Stamp, ms: u32) -> std::cmp::Ordering {
    let ticks = (later.pts - earlier.pts) as u128;
    (ticks * u128::from(later.num) * 1_000).cmp(&(u128::from(later.den) * u128::from(ms)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameClass {
    Absent,
    Present(u16),
    Ambiguous,
}

#[derive(Clone, Copy)]
struct Feature {
    address: usize,
    step: usize,
    // At most one sample from each 2x2 cell for a given gradient axis.
    cell: usize,
    off: i16,
    on: i16,
    off_sum: i16,
    on_sum: i16,
    rank: i16,
}

fn contrast(image: &[u8], address: usize, step: usize) -> (i16, i16) {
    let a = i16::from(image[address - step]);
    let b = i16::from(image[address + step]);
    (b - a, b + a)
}

fn retain_feature(bucket: &mut Vec<Feature>, f: Feature, max: usize) {
    if let Some(same) = bucket
        .iter_mut()
        .find(|other| other.cell == f.cell && other.step == f.step)
    {
        if f.rank > same.rank {
            *same = f;
        }
    } else if bucket.len() < max {
        bucket.push(f);
    } else if let Some(lowest) = bucket.iter_mut().min_by_key(|other| other.rank) {
        if f.rank > lowest.rank {
            *lowest = f;
        }
    }
}

fn support(buckets: &mut [Vec<Feature>; TILES]) -> (usize, usize) {
    for bucket in buckets.iter_mut() {
        if bucket.len() < 3 {
            bucket.clear();
        }
    }
    (
        buckets.iter().filter(|bucket| !bucket.is_empty()).count(),
        buckets.iter().map(Vec::len).sum(),
    )
}

struct Orientation {
    // Reuse the compact feature layout; 'off' is the reflected *positive*
    // slope in this coordinate basis, not the actual absent reference.
    tiles: [Vec<Feature>; TILES],
    cells: usize,
    features: usize,
}

impl Orientation {
    fn matches(&self, image: &[u8]) -> bool {
        let mut agreeing = 0;
        let mut cells = 0;
        for bucket in self.tiles.iter().filter(|bucket| !bucket.is_empty()) {
            let count = bucket
                .iter()
                .filter(|feature| {
                    let (slope, _) = contrast(image, feature.address, feature.step);
                    let separation = i32::from((feature.on - feature.off).abs());
                    let error = i32::from((slope - feature.on).abs());
                    // Inside 43% of the original/mirrored slope separation is
                    // closer to the original, regardless of sign. Per-tile
                    // voting prevents a broad common bar from masking one half.
                    error * 100 <= separation * 43
                })
                .count();
            agreeing += count;
            cells += usize::from(count * 2 >= bucket.len());
        }
        agreeing * 100 >= self.features * 60 && cells * 2 > self.cells
    }
}

struct Template {
    tiles: [Vec<Feature>; TILES],
    cells: usize,
    features: usize,
    orientation: Option<Orientation>,
}

impl Template {
    fn train(roi: Roi, off: &[u8], on: &[u8], cancel: &AtomicBool) -> Result<Self> {
        roi.validate()?;
        ensure!(
            off.len() == FRAME_BYTES && on.len() == FRAME_BYTES,
            "Образцы подсказки имеют неверный размер"
        );
        let mut tiles: [Vec<Feature>; TILES] = std::array::from_fn(|_| Vec::new());
        for bucket in &mut tiles {
            bucket.try_reserve_exact(PER_TILE)?;
        }
        let mut orientation: [Vec<Feature>; TILES] = std::array::from_fn(|_| Vec::new());
        for bucket in &mut orientation {
            bucket.try_reserve_exact(ORIENTATION_PER_TILE)?;
        }
        let fw = WIDTH as usize;
        let width = roi.width as usize;
        let height = roi.height as usize;
        for y in 1..height - 1 {
            check_cancel(cancel)?;
            for x in 1..width - 1 {
                let address = (roi.y as usize + y) * fw + roi.x as usize + x;
                let tile = (y * TILE_SIDE / height) * TILE_SIDE + x * TILE_SIDE / width;
                let reflected = address - x + (width - 1 - x);
                for step in [1, fw] {
                    let (old, off_sum) = contrast(off, address, step);
                    let (new, on_sum) = contrast(on, address, step);
                    // Use newly introduced, conspicuous local edges, not
                    // global brightness or all background differences. These
                    // thresholds are in 8-bit codes after fixed gray resize.
                    let separation = (new - old).abs();
                    let stronger = new.abs() - old.abs();
                    if new.abs() < 24 || separation < 26 || stronger < 12 {
                        continue;
                    }
                    let f = Feature {
                        address,
                        step,
                        cell: (y / 2) * (REF_MAX_WIDTH as usize / 2) + x / 2,
                        off: old,
                        on: new,
                        off_sum,
                        on_sum,
                        rank: separation + stronger,
                    };
                    retain_feature(&mut tiles[tile], f, PER_TILE);
                    let (mirror_on, _) = contrast(on, reflected, step);
                    let (mirror_off, _) = contrast(off, reflected, step);
                    // A horizontal reflection reverses the x derivative,
                    // but retains the y derivative. Test *taught change*
                    // too, excluding pre-existing asymmetric background.
                    let sign = if step == 1 { -1 } else { 1 };
                    let mirror_on = sign * mirror_on;
                    let mirror_off = sign * mirror_off;
                    let geometry = (new - mirror_on).abs();
                    let taught = ((new - old) - (mirror_on - mirror_off)).abs();
                    if geometry >= 26 && taught >= 26 {
                        retain_feature(
                            &mut orientation[tile],
                            Feature {
                                off: mirror_on,
                                rank: geometry + taught,
                                ..f
                            },
                            ORIENTATION_PER_TILE,
                        );
                    }
                }
            }
        }
        // Sparse single-pixel/line patterns are too easy to confuse. Keep
        // spatial voting independent of a single dominant tile or direction.
        let (cells, features) = support(&mut tiles);
        let across = tiles.iter().flatten().filter(|f| f.step == 1).count();
        ensure!(
            cells >= 3 && features >= 14 && across.min(features - across) >= 4,
            "Образцы слабо различаются: выберите устойчивую подсказку с заметными контурами в обеих осях и более точную область"
        );
        let (distinct_cells, distinct_features) = support(&mut orientation);
        // Truly symmetric (or too sparsely discriminating) cues simply
        // keep the original classifier. Their orientation is unobservable.
        let orientation = (distinct_cells >= 2 && distinct_features >= 8).then_some(Orientation {
            tiles: orientation,
            cells: distinct_cells,
            features: distinct_features,
        });
        Ok(Self {
            tiles,
            cells,
            features,
            orientation,
        })
    }

    fn classify(&self, image: &[u8]) -> FrameClass {
        debug_assert_eq!(image.len(), FRAME_BYTES);
        let mut positive = 0;
        let mut negative = 0;
        let mut pos_cells = 0;
        let mut neg_cells = 0;
        let mut quality = 0_u32;
        for bucket in self.tiles.iter().filter(|b| !b.is_empty()) {
            let mut pos = 0;
            let mut neg = 0;
            for feature in bucket {
                let (slope, sum) = contrast(image, feature.address, feature.step);
                let from_on = i32::from((slope - feature.on).abs());
                let from_off = i32::from((slope - feature.off).abs());
                let separation = i32::from((feature.on - feature.off).abs());
                // Both conceptually disjoint models must agree: a close
                // positive must also not fit the negative reference. The
                // broad pair-mean gate stops unrelated scenes from arming on
                // similar gradients at wildly different brightness.
                if from_on * 100 <= separation * 43
                    && from_off * 100 >= separation * 57
                    && (sum - feature.on_sum).abs() <= 132
                {
                    pos += 1;
                    quality += 1_000 - (from_on * 1_000 / separation) as u32;
                } else if from_off * 100 <= separation * 48
                    && from_on * 100 >= separation * 52
                    && (sum - feature.off_sum).abs() <= 164
                {
                    neg += 1;
                }
            }
            positive += pos;
            negative += neg;
            pos_cells += usize::from(pos * 100 >= bucket.len() * 60);
            neg_cells += usize::from(neg * 100 >= bucket.len() * 60);
        }
        if positive * 100 >= self.features * 72
            && pos_cells * 100 >= self.cells * 70
            && negative * 100 <= self.features * 21
        {
            if self
                .orientation
                .as_ref()
                .is_some_and(|shape| !shape.matches(image))
            {
                return FrameClass::Ambiguous;
            }
            // Evidence amount and per-edge contrast closeness, both
            // independent of loudness or any timebase/codec metadata.
            let score = (positive as u32 * 1_000 + quality) / (self.features as u32 * 2);
            FrameClass::Present(score as u16)
        } else if negative * 100 >= self.features * 72
            && neg_cells * 100 >= self.cells * 70
            && positive * 100 <= self.features * 16
        {
            FrameClass::Absent
        } else {
            FrameClass::Ambiguous
        }
    }
}

#[derive(Clone, Copy)]
enum State {
    NeedOff,
    Off {
        first: Stamp,
    },
    Armed,
    On {
        onset: Stamp,
        score: u16,
        count: u32,
    },
    Continuing {
        reported: bool,
    },
}

struct Tracker {
    last: Option<Stamp>,
    state: State,
    events: Vec<Detection>,
    uncertain: u32,
}

impl Tracker {
    fn new() -> Result<Self> {
        let mut events = Vec::new();
        events.try_reserve_exact(MAX_EVENTS)?;
        Ok(Self {
            last: None,
            state: State::NeedOff,
            events,
            uncertain: 0,
        })
    }

    fn observe(&mut self, now: Stamp, class: FrameClass) {
        if self
            .last
            .is_some_and(|last| compare_elapsed(now, last, MAX_NEIGHBOR_MS).is_gt())
        {
            self.finish();
        }
        self.last = Some(now);
        match (self.state, class) {
            (State::Off { first }, FrameClass::Absent) => {
                if !compare_elapsed(now, first, ARM_MS).is_lt() {
                    self.state = State::Armed;
                }
            }
            (State::Armed, FrameClass::Absent) => {}
            (State::Armed, FrameClass::Present(score)) => {
                self.state = State::On {
                    onset: now,
                    score,
                    count: 1,
                };
            }
            (
                State::On {
                    onset,
                    score,
                    count,
                },
                FrameClass::Present(_),
            ) => {
                let count = count + 1;
                if count >= MATCH_COUNT && !compare_elapsed(now, onset, MATCH_MS).is_lt() {
                    let reported = self.events.len() < MAX_EVENTS;
                    if reported {
                        self.events.push(Detection { onset, score });
                    } else {
                        self.uncertain += count;
                    }
                    self.state = State::Continuing { reported };
                } else {
                    self.state = State::On {
                        onset,
                        score,
                        count,
                    };
                }
            }
            (State::Continuing { reported }, FrameClass::Present(_)) => {
                self.uncertain += u32::from(!reported);
            }
            (_, FrameClass::Absent) => {
                self.finish();
                self.state = State::Off { first: now };
            }
            (_, FrameClass::Ambiguous | FrameClass::Present(_)) => {
                self.finish();
                self.uncertain += 1;
            }
        }
    }

    fn finish(&mut self) {
        if let State::On { count, .. } = self.state {
            self.uncertain += count;
        }
        self.state = State::NeedOff;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROI: Roi = Roi {
        x: 329,
        y: 17,
        width: 96,
        height: 40,
    };

    // An asymmetric authored glyph, not a game image. Its negative has
    // low-amplitude texture, and the positive only paints a bounded shape.
    fn pictures() -> (Vec<u8>, Vec<u8>) {
        let w = WIDTH as usize;
        let off = (0..FRAME_BYTES)
            .map(|i| (44 + (i % w * 3 + i / w * 5) % 7) as u8)
            .collect::<Vec<_>>();
        let mut on = off.clone();
        for y in 0..ROI.height as usize {
            for x in 0..ROI.width as usize {
                if (6..=30).contains(&y)
                    && (
                        // Distinct rows, corners, blank spaces and right cap.
                        (17..=24).contains(&x)
                            || ((24..=53).contains(&x)
                                && ((8..=12).contains(&y) || (20..=24).contains(&y)))
                            || ((63..=80).contains(&x) && x + y > 83 && x + y < 92)
                    )
                {
                    on[(ROI.y as usize + y) * w + ROI.x as usize + x] = 220;
                }
            }
        }
        (off, on)
    }

    fn stamp(ordinal: u32, ticks: i64) -> Stamp {
        Stamp {
            ordinal,
            pts: ticks,
            num: 1,
            den: 100_000,
        }
    }

    #[test]
    fn rejects_empty_outside_overflowing_and_duplicate_frame_selection() {
        let mut config = CueConfig {
            roi: ROI,
            absent: 8,
            present: 2,
            begin: 7,
            end: MAX_FRAMES,
        };
        assert!(config.validate().is_ok());
        config.end = MAX_FRAMES + 1;
        assert!(config.validate().is_err());
        config.end = config.begin;
        assert!(config.validate().is_err());
        config.end = MAX_FRAMES;
        config.present = config.absent;
        assert!(config.validate().is_err());
        config.present = MAX_FRAMES;
        assert!(config.validate().is_err());
        assert!(Roi { x: u32::MAX, ..ROI }.validate().is_err());
        assert!(Roi {
            height: u32::MAX,
            ..ROI
        }
        .validate()
        .is_err());
        assert!(Roi { width: 7, ..ROI }.validate().is_err());
        assert!(Roi {
            x: WIDTH - 192,
            y: HEIGHT - 80,
            width: 192,
            height: 80
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn weak_brightness_only_or_one_axis_examples_refuse() {
        let cancel = AtomicBool::new(false);
        let off = vec![40; FRAME_BYTES];
        let bright = vec![200; FRAME_BYTES];
        assert!(Template::train(ROI, &off, &off, &cancel).is_err());
        assert!(Template::train(ROI, &off, &bright, &cancel).is_err());
        let mut striped = off.clone();
        for (i, sample) in striped.iter_mut().enumerate() {
            if i % WIDTH as usize % 8 < 4 {
                *sample = 220;
            }
        }
        assert!(Template::train(ROI, &off, &striped, &cancel).is_err());
        let (_, on) = pictures();
        assert!(Template::train(ROI, &off, &on[..FRAME_BYTES - 1], &cancel).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert!(Template::train(ROI, &off, &on, &cancel).is_err());
    }

    #[test]
    fn bounded_structural_template_matches_hud_not_coarse_brightness_or_weak_blend() -> Result<()> {
        let (off, on) = pictures();
        let cancel = AtomicBool::new(false);
        let model = Template::train(ROI, &off, &on, &cancel)?;
        assert!((14..=384).contains(&model.features));
        assert_eq!(model.classify(&off), FrameClass::Absent);
        assert_eq!(model.classify(&on), FrameClass::Present(1_000));
        let shift = |v: u8| (v + 18).min(255);
        let lit: Vec<_> = on.iter().copied().map(shift).collect();
        assert_eq!(model.classify(&lit), FrameClass::Present(1_000));
        let similar: Vec<_> = off
            .iter()
            .zip(&on)
            .map(|(&a, &b)| (u16::from(a) + u16::from(b)).div_ceil(2) as u8)
            .collect();
        assert_eq!(model.classify(&similar), FrameClass::Ambiguous);
        let shifted: Vec<_> = on
            .iter()
            .copied()
            .cycle()
            .skip(12)
            .take(FRAME_BYTES)
            .collect();
        assert!(!matches!(model.classify(&shifted), FrameClass::Present(_)));
        // A foreground outside the manually chosen ROI has no effect.
        let mut elsewhere = off.clone();
        elsewhere[..WIDTH as usize * ROI.y as usize].fill(210);
        assert_eq!(model.classify(&elsewhere), FrameClass::Absent);
        Ok(())
    }

    #[test]
    fn vfr_confirmation_boundaries_avoid_ms_rounding_and_keep_first_physical_onset() -> Result<()> {
        use FrameClass::{Absent, Present};
        let mut tracker = Tracker::new()?;
        // Width of one real tick is .01ms. Neither 64.99 nor 49.99 is
        // rounded through integer milliseconds to count as confirmation.
        let rows = [
            (0, Absent),
            (3_407, Absent),
            (6_499, Absent),
            (6_500, Absent),
            (7_111, Present(849)),
            (9_113, Present(910)),
            (12_110, Present(961)),
            (12_111, Present(987)),
            (13_509, Present(947)),
        ];
        for (i, (ticks, class)) in rows.into_iter().enumerate() {
            tracker.observe(stamp(i as u32, ticks), class);
            if i <= 6 {
                assert!(tracker.events.is_empty());
            }
        }
        assert_eq!(
            tracker.events,
            [Detection {
                onset: stamp(4, 7_111),
                score: 849
            }]
        );
        assert_eq!(tracker.uncertain, 0);
        let mut early = Tracker::new()?;
        for (i, (ticks, class)) in [
            (0, Absent),
            (6_499, Absent),
            (6_500, Present(950)),
            (9_000, Present(950)),
            (12_500, Present(950)),
        ]
        .into_iter()
        .enumerate()
        {
            early.observe(stamp(i as u32, ticks), class);
        }
        assert!(early.events.is_empty());
        assert_eq!(early.uncertain, 3);
        Ok(())
    }

    #[test]
    fn persistent_start_gap_single_flash_ambiguous_and_pending_eof_cannot_create_events(
    ) -> Result<()> {
        use FrameClass::{Absent, Ambiguous, Present};
        let p = Present(973);
        let rows = [
            (0, p),
            (3_000, p),
            (6_000, p),
            (9_001, p), // already active
            (10_000, Absent),
            (16_500, Absent),
            (17_000, p),
            (20_000, Absent), // flash
            (26_500, Absent),
            (27_000, p),
            (42_001, p),
            (45_000, p),
            (50_000, p), // gap
            (51_000, Absent),
            (57_500, Absent),
            (58_000, Ambiguous),
            (60_000, p),
            (63_000, p),
            (66_000, p), // unclear onset
            (67_000, Absent),
            (73_500, Absent),
            (73_501, p),
            (76_501, p), // EOF
        ];
        let mut tracker = Tracker::new()?;
        for (i, (ticks, class)) in rows.into_iter().enumerate() {
            tracker.observe(stamp(i as u32, ticks), class);
        }
        tracker.finish();
        assert!(tracker.events.is_empty());
        assert_eq!(tracker.uncertain, 15);
        // Exactly 150ms is a continuous neighbor, but cannot by itself
        // supply the required third observation.
        let mut inclusive = Tracker::new()?;
        for (i, (ticks, class)) in [
            (0, Absent),
            (6_500, Absent),
            (7_000, p),
            (22_000, p),
            (22_001, p),
        ]
        .into_iter()
        .enumerate()
        {
            inclusive.observe(stamp(i as u32, ticks), class);
        }
        assert_eq!(inclusive.events[0].onset, stamp(2, 7_000));
        Ok(())
    }

    #[test]
    fn event_cap_preserves_only_ordered_unique_confirmed_appearances() -> Result<()> {
        let mut tracker = Tracker::new()?;
        for i in 0..130_u32 {
            for (j, (t, class)) in [
                (0, FrameClass::Absent),
                (6_500, FrameClass::Absent),
                (8_000, FrameClass::Present(900)),
                (10_000, FrameClass::Present(930)),
                (13_000, FrameClass::Present(990)),
                (15_000, FrameClass::Present(990)),
            ]
            .into_iter()
            .enumerate()
            {
                tracker.observe(stamp(i * 6 + j as u32, i64::from(i) * 16_000 + t), class);
            }
        }
        tracker.finish();
        assert_eq!(tracker.events.len(), MAX_EVENTS);
        assert_eq!(tracker.uncertain, 8);
        for (i, event) in tracker.events.into_iter().enumerate() {
            assert_eq!(event.onset.ordinal, i as u32 * 6 + 2);
            assert_eq!(event.score, 900);
        }
        Ok(())
    }

    #[test]
    fn timeline_invariants_refuse_nonphysical_ordinals_reversal_and_clock_switch() {
        assert!(validate_stamp(stamp(0, 0), 0, None).is_ok());
        assert!(validate_stamp(stamp(0, 1), 0, None).is_err());
        assert!(validate_stamp(stamp(1, -1), 1, None).is_err());
        assert!(validate_stamp(stamp(1, 0), 1, Some(stamp(0, 0))).is_err());
        assert!(validate_stamp(stamp(9, 20), 8, None).is_err());
        assert!(validate_stamp(
            Stamp {
                num: 2,
                den: 200_000,
                ..stamp(1, 9)
            },
            1,
            Some(stamp(0, 0))
        )
        .is_err());
        assert!(compare_elapsed(
            Stamp {
                num: u32::MAX,
                den: 1,
                ..stamp(1, i64::MAX)
            },
            stamp(0, 0),
            MAX_NEIGHBOR_MS,
        )
        .is_gt());
    }

    fn horizontal_copy(pixels: &[u8], roi: Roi) -> Vec<u8> {
        let w = WIDTH as usize;
        let mut mirrored = pixels.to_vec();
        for y in roi.y..roi.y + roi.height {
            let at = y as usize * w + roi.x as usize;
            mirrored[at..at + roi.width as usize].reverse();
        }
        mirrored
    }

    fn symmetric_frame(off: &[u8], roi: Roi) -> Vec<u8> {
        let mut on = off.to_vec();
        for y in 4..roi.height - 4 {
            for x in 4..roi.width - 4 {
                if x < 8 || x >= roi.width - 8 || y < 8 || y >= roi.height - 8 {
                    on[((roi.y + y) * WIDTH + roi.x + x) as usize] = 217;
                }
            }
        }
        on
    }

    #[test]
    fn positive_hud_orientation_retains_true_identity_when_shared_border_fits_its_mirror(
    ) -> Result<()> {
        let off = vec![48; FRAME_BYTES];
        let mut positive = symmetric_frame(&off, ROI);
        for y in 15..26 {
            for x in 18..31 {
                if x < 22 || y < 19 || (x + y) % 8 < 3 {
                    positive[((ROI.y + y) * WIDTH + ROI.x + x) as usize] = 213;
                }
            }
        }
        let reflected = horizontal_copy(&positive, ROI);
        assert_ne!(positive, reflected);
        let mut t = Template::train(ROI, &off, &positive, &AtomicBool::new(false))?;
        let orientation = t
            .orientation
            .take()
            .context("lost genuine asymmetric support")?;
        assert!((8..=192).contains(&orientation.features));
        assert_eq!(t.classify(&positive), FrameClass::Present(1_000));
        assert!(
            matches!(t.classify(&reflected), FrameClass::Present(_)),
            "in this independent fixture ordinary shared-border voting should be fooled"
        );
        t.orientation = Some(orientation);
        assert_eq!(t.classify(&reflected), FrameClass::Ambiguous);
        assert_eq!(t.classify(&positive), FrameClass::Present(1_000));
        assert_eq!(t.classify(&off), FrameClass::Absent);
        Ok(())
    }

    #[test]
    fn symmetric_taught_shape_keeps_legacy_fit_even_with_unrelated_asymmetric_background(
    ) -> Result<()> {
        let plain = vec![51; FRAME_BYTES];
        let symmetric = symmetric_frame(&plain, ROI);
        assert_eq!(horizontal_copy(&symmetric, ROI), symmetric);
        let t = Template::train(ROI, &plain, &symmetric, &AtomicBool::new(false))?;
        assert!(t.orientation.is_none());
        assert_eq!(t.classify(&symmetric), FrameClass::Present(1_000));

        // Identical corner gradients are taught around a stationary
        // asymmetric background patch not introduced by the alert.
        let mut off = plain;
        for y in 14..24 {
            for x in 11..21 {
                off[((ROI.y + y) * WIDTH + ROI.x + x) as usize] = 185;
            }
        }
        let positive = symmetric_frame(&off, ROI);
        assert_ne!(horizontal_copy(&positive, ROI), positive);
        let t = Template::train(ROI, &off, &positive, &AtomicBool::new(false))?;
        assert!(
            t.orientation.is_none(),
            "must not learn unrelated stable scenery"
        );
        assert_eq!(t.classify(&positive), FrameClass::Present(1_000));
        Ok(())
    }
}
