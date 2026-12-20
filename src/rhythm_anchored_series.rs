//! Exact manual Rhythm markers from two user-authored adjacent beats.
//! This is an integer planning operation, not a tempo detector or a write.

use crate::rhythm::{validate_beat_markers, BeatMarker, MAX_BEAT_MARKERS, MAX_BEAT_MARKER_SAMPLE};
use anyhow::{ensure, Context, Result};
use std::ops::Range;

pub const MAX_ANCHORED_RHYTHM_BEATS: usize = 64;
const MIN_ANCHORED_RHYTHM_BEATS: usize = 3;
// 60 seconds × 48,000 samples / 240 BPM and / 45 BPM respectively.
const MIN_PERIOD_SAMPLES: u64 = 12_000;
const MAX_PERIOD_SAMPLES: u64 = 64_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchoredRhythmPlan {
    /// Increasing absolute Program samples, including both entered anchors.
    pub samples: Vec<u64>,
    pub period: u64,
    pub added: usize,
    pub reused: usize,
    /// Canonical candidate marker list; if added is zero the caller must not write it.
    pub next: Vec<BeatMarker>,
}

/// Plan a finite forward-only series inside an already established exclusive
/// Program sample range. Existing exact matches are reused, while an off-grid
/// marker between the first and last beats refuses the whole plan.
pub fn plan_anchored_rhythm_series(
    bounds: Range<u64>,
    first: u64,
    second: u64,
    count: usize,
    installed: &[BeatMarker],
) -> Result<AnchoredRhythmPlan> {
    ensure!(
        (MIN_ANCHORED_RHYTHM_BEATS..=MAX_ANCHORED_RHYTHM_BEATS).contains(&count),
        "В ручной серии должно быть от {MIN_ANCHORED_RHYTHM_BEATS} до {MAX_ANCHORED_RHYTHM_BEATS} ударов, включая две опоры"
    );
    ensure!(
        bounds.start < bounds.end && bounds.contains(&first),
        "Первая опора должна находиться внутри выбранного диапазона"
    );
    let period = second
        .checked_sub(first)
        .context("Вторая опора должна быть позже первой")?;
    ensure!(period != 0, "Вторая опора должна быть позже первой");
    ensure!(
        (MIN_PERIOD_SAMPLES..=MAX_PERIOD_SAMPLES).contains(&period),
        "Расстояние между опорами: 12 000–64 000 сэмплов (45–240 BPM)"
    );
    let last = period
        .checked_mul((count - 1) as u64)
        .and_then(|distance| first.checked_add(distance))
        .context("Последний удар вышел за пределы шкалы сэмплов")?;
    ensure!(
        last < bounds.end && last <= MAX_BEAT_MARKER_SAMPLE,
        "Последний удар ({last}) выходит за выбранный диапазон или предел маркеров Program"
    );

    // This shared validator checks its cap before allocating, and preserves
    // the existing marker rules even for an all-reused plan.
    validate_beat_markers(installed)?;
    let mut matched = [false; MAX_ANCHORED_RHYTHM_BEATS];
    let mut reused = 0;
    let mut next_id = 0u64;
    for marker in installed {
        next_id = next_id.max(marker.id);
        if !(first..=last).contains(&marker.sample) {
            continue;
        }
        let offset = marker.sample - first;
        ensure!(
            offset % period == 0,
            "Конфликт: существующий маркер #{} на сэмпле {} не совпадает с ручной серией",
            marker.id,
            marker.sample
        );
        // (last - first) / period == count - 1 and duplicate samples have
        // already been refused; each match therefore occupies one valid cell.
        matched[(offset / period) as usize] = true;
        reused += 1;
    }
    let added = count - reused;
    let total = installed.len() + added;
    ensure!(
        total <= MAX_BEAT_MARKERS,
        "Лимит {MAX_BEAT_MARKERS} маркеров: сейчас {}, новых {added}",
        installed.len()
    );
    next_id
        .checked_add(added as u64)
        .context("Не осталось свободных ID для ручной серии")?;

    let mut samples = Vec::new();
    samples.try_reserve_exact(count)?;
    let mut next = Vec::new();
    next.try_reserve_exact(total)?;
    next.extend_from_slice(installed);
    for (index, &already_present) in matched[..count].iter().enumerate() {
        // The last position and complete ID allocation were checked above.
        let sample = first + period * index as u64;
        samples.push(sample);
        if !already_present {
            next_id += 1;
            next.push(BeatMarker {
                sample,
                id: next_id,
            });
        }
    }
    next.sort_unstable_by_key(|marker| (marker.sample, marker.id));
    Ok(AnchoredRhythmPlan {
        samples,
        period,
        added,
        reused,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(id: u64, sample: u64) -> BeatMarker {
        BeatMarker { id, sample }
    }

    #[test]
    fn exact_end_rates_count_and_non_millisecond_anchors() {
        for (second, period, expected) in [
            (12_007, 12_000, [7, 12_007, 24_007]),
            (64_007, 64_000, [7, 64_007, 128_007]),
            (30_019, 30_012, [7, 30_019, 60_031]),
        ] {
            let plan = plan_anchored_rhythm_series(7..expected[2] + 1, 7, second, 3, &[]).unwrap();
            assert_eq!(plan.samples, expected);
            assert_eq!((plan.period, plan.added, plan.reused), (period, 3, 0));
            assert_eq!(
                plan.next,
                [
                    mark(1, expected[0]),
                    mark(2, expected[1]),
                    mark(3, expected[2])
                ]
            );
        }

        let plan = plan_anchored_rhythm_series(0..800_000, 19_999, 32_000, 64, &[]).unwrap();
        assert_eq!(plan.samples.len(), 64);
        assert_eq!(&plan.samples[..3], &[19_999, 32_000, 44_001]);
        assert_eq!(plan.samples[63], 776_062);
        assert_eq!(plan.next[63], mark(64, 776_062));
        assert!(plan
            .samples
            .windows(2)
            .all(|pair| pair[1] - pair[0] == 12_001));

        assert_eq!(
            plan_anchored_rhythm_series(0..24_001, 0, 12_000, 3, &[])
                .unwrap()
                .samples,
            [0, 12_000, 24_000]
        );
    }

    #[test]
    fn refuses_bad_anchors_counts_exclusive_out_and_overflow() {
        for (bounds, first, second, count) in [
            (8..100_000, 7, 12_007, 3),
            (7..7, 7, 12_007, 3),
            (8..7, 7, 12_007, 3),
            (0..100_000, 8, 7, 3),
            (0..100_000, 7, 7, 3),
            (0..100_000, 7, 12_006, 3),
            (0..200_000, 7, 64_008, 3),
            (0..24_007, 7, 12_007, 3),
            (0..12_006, 7, 12_007, 3),
            (0..100_000, 7, 12_007, 0),
            (0..100_000, 7, 12_007, 2),
            (0..1_000_000, 7, 12_007, 65),
            (0..u64::MAX, 7, 12_007, usize::MAX),
            (0..u64::MAX, u64::MAX - 23_999, u64::MAX - 11_999, 3),
        ] {
            assert!(plan_anchored_rhythm_series(bounds, first, second, count, &[]).is_err());
        }
        let max = MAX_BEAT_MARKER_SAMPLE;
        let edge = |end| {
            plan_anchored_rhythm_series(max - 24_000..end, max - 24_000, max - 12_000, 3, &[])
        };
        assert_eq!(edge(max + 1).unwrap().samples[2], max);
        assert!(edge(max).is_err());
        assert!(
            plan_anchored_rhythm_series(0..max + 2, max - 23_999, max - 11_999, 3, &[]).is_err()
        );
    }

    #[test]
    fn preserves_records_reuses_exact_matches_and_allocates_ids_in_sample_order() {
        let installed = [mark(900, 36_008), mark(3, 12_007), mark(5, 6), mark(17, 7)];
        let snapshot = installed;
        let plan = plan_anchored_rhythm_series(7..36_008, 7, 12_007, 4, &installed).unwrap();
        assert_eq!(plan.samples, [7, 12_007, 24_007, 36_007]);
        assert_eq!((plan.added, plan.reused), (2, 2));
        assert_eq!(
            plan.next,
            [
                mark(5, 6),
                mark(17, 7),
                mark(3, 12_007),
                mark(901, 24_007),
                mark(902, 36_007),
                mark(900, 36_008),
            ]
        );
        assert_eq!(installed, snapshot);
        assert_eq!(
            plan_anchored_rhythm_series(7..36_008, 7, 12_007, 4, &installed).unwrap(),
            plan
        );
        let all_reused = plan_anchored_rhythm_series(7..36_008, 7, 12_007, 4, &plan.next).unwrap();
        assert_eq!((all_reused.added, all_reused.reused), (0, 4));
        assert_eq!(all_reused.next, plan.next);
    }

    #[test]
    fn never_merges_an_off_series_neighbor_inside_the_closed_series_interval() {
        for conflict in [8, 12_006, 12_008, 24_006] {
            let installed = [
                mark(1, 7),
                mark(2, 12_007),
                mark(3, 24_007),
                mark(119, conflict),
            ];
            let error =
                plan_anchored_rhythm_series(0..50_000, 7, 12_007, 3, &installed).unwrap_err();
            assert!(error
                .to_string()
                .contains(&format!("#119 на сэмпле {conflict}")));
            assert_eq!(installed[3], mark(119, conflict));
        }
        let installed = [mark(11, 6), mark(12, 24_008)];
        let accepted = plan_anchored_rhythm_series(0..50_000, 7, 12_007, 3, &installed).unwrap();
        assert_eq!(accepted.next[0], installed[0]);
        assert_eq!(accepted.next[4], installed[1]);
    }

    #[test]
    fn cap_and_id_exhaustion_allow_noop_but_never_partial_insert() {
        let mut installed = (0..(MAX_BEAT_MARKERS - 3) as u64)
            .map(|index| mark(1 + index, index))
            .collect::<Vec<_>>();
        let range = 40_005..100_000;
        let fill = |items: &[BeatMarker]| {
            plan_anchored_rhythm_series(range.clone(), 40_005, 52_005, 3, items)
        };
        let capacity = fill(&installed).unwrap();
        assert_eq!(capacity.next.len(), MAX_BEAT_MARKERS);
        installed.push(mark(9_000, 2_000));
        assert!(fill(&installed).is_err());
        let mut full = capacity.next;
        full.last_mut().unwrap().id = u64::MAX;
        let noop = fill(&full).unwrap();
        assert_eq!((noop.added, noop.reused), (0, 3));
        assert_eq!(noop.next, full);

        let one = [mark(u64::MAX - 2, 40_005)];
        let exact = fill(&one).unwrap();
        assert_eq!(
            exact.next,
            [one[0], mark(u64::MAX - 1, 52_005), mark(u64::MAX, 64_005)]
        );
        assert!(fill(&[mark(u64::MAX - 1, 40_005)]).is_err());
        assert!(fill(&[mark(u64::MAX, 1)]).is_err());
    }

    #[test]
    fn validates_all_installed_markers_even_when_outside_the_series() {
        let series = [mark(1, 7), mark(2, 12_007), mark(3, 24_007)];
        for bad in [
            mark(0, 100_000),
            mark(1, 100_000),
            mark(9, 12_007),
            mark(9, MAX_BEAT_MARKER_SAMPLE + 1),
        ] {
            let mut installed = series.to_vec();
            installed.push(bad);
            assert!(plan_anchored_rhythm_series(0..50_000, 7, 12_007, 3, &installed).is_err());
        }
        let over = vec![mark(1, 0); MAX_BEAT_MARKERS + 1];
        assert!(plan_anchored_rhythm_series(0..50_000, 7, 12_007, 3, &over).is_err());
    }
}
