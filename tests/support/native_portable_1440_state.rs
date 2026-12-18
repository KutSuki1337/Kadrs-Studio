//! Shared only by QA-NATIVE-PORTABLE-1440P120. The accepted project starts
//! in the old wire form; only the real Native planner installs the sidecar.
use anyhow::{ensure, Context, Result};
use kadrs::{
    media::MediaTools,
    native_v1::{project_ms, NativeSpan, NativeV1},
    precision_edit::{plan_native, Operation, PrecisionChange},
    three_point_source::SourceProof,
    timeline::{AudioClip, Timeline},
    track_locks::{authorize_edit, Lane},
};
use std::{path::Path, sync::atomic::AtomicBool};

pub const WIDTH: u32 = 2560;
pub const HEIGHT: u32 = 1440;
pub const FPS: u32 = 120;
pub const MIDDLE_ID: u64 = 2;
pub const BASE_SOURCE: [[u64; 2]; 3] = [[0, 36], [60, 108], [132, 168]];
pub const SLIPPED_SOURCE: [[u64; 2]; 3] = [[0, 36], [61, 109], [132, 168]];
pub const PROGRAMME: [[u64; 2]; 3] = [[0, 36], [36, 84], [84, 120]];

/// Author the frozen old-form project with real MediaTools/Timeline APIs,
/// without using or claiming the GUI edit. CFR is certified before seeding.
/// The independent fixture validator checks original raster/PCM/physical IDs.
pub fn base(tools: &MediaTools, video: &Path, audio: &Path) -> Result<Timeline> {
    let source = tools.probe(video)?;
    let cancel = AtomicBool::new(false);
    let proof = SourceProof::verify(tools, &source, FPS, &cancel)?;
    ensure!(
        proof.frame_count() >= 180 && !source.has_audio,
        "Need ≥180 physical original CFR120 frames and no embedded sound"
    );
    let (a1, duration_ms) = tools.probe_audio(audio)?;
    ensure!(
        duration_ms == 2_000,
        "The original A1 fixture is two seconds"
    );
    let mut cut = Timeline::default();
    cut.base.width = WIDTH;
    cut.base.height = HEIGHT;
    cut.base.fps = FPS;
    for (index, [first, end]) in BASE_SOURCE.into_iter().enumerate() {
        let id = cut.append_video(source.clone())?;
        ensure!(id as usize == index + 1, "Fixture IDs must be 1, 2, 3");
        cut.trim_video(index, project_ms(FPS, first)?, project_ms(FPS, end)?)?;
    }
    cut.audio.push(AudioClip {
        id: cut.fresh_id()?,
        path: a1,
        source_duration_ms: duration_ms,
        in_ms: 200,
        out_ms: 1_100,
        start_ms: 50,
        gain: 0.75,
        track: 0,
    });
    check_clock(&cut, BASE_SOURCE)?;
    ensure!(cut.native_v1.is_none());
    proof.revalidate(&source)?;
    Ok(cut)
}

/// Calculate only the approved +1 source-frame operation on V1 ID2.
pub fn slip(cut: &Timeline) -> Result<Timeline> {
    check_clock(cut, BASE_SOURCE)?;
    ensure!(
        cut.native_v1.is_none(),
        "This witness starts in the old .kadrs form"
    );
    let result = plan_native(
        cut,
        MIDDLE_ID,
        Operation::Slip,
        1,
        cut.track_locks.is_edit_locked(Lane::V1),
    )?
    .context("The real Native Slip must return one change")?;
    ensure!(
        result.proof_ids == [MIDDLE_ID, 1, 3]
            && result.changes
                == [PrecisionChange {
                    id: MIDDLE_ID,
                    before: [36, 84, 60, 108],
                    after: [36, 84, 61, 109]
                }],
        "Slip must prove all originals on initial conversion but edit only ID2"
    );
    let after = result.timeline;
    ensure!(
        after.native_v1.is_some(),
        "Slip did not install the authoritative sidecar"
    );
    check_clock(&after, SLIPPED_SOURCE)?;
    ensure!(
        (after.base.clips[1].in_ms, after.base.clips[1].out_ms) == (508, 908),
        "The legacy shadow must be derived; never use it as the video source boundaries"
    );
    let mut normalized = after.clone();
    normalized.native_v1 = None;
    normalized.base.clips[1].in_ms = cut.base.clips[1].in_ms;
    normalized.base.clips[1].out_ms = cut.base.clips[1].out_ms;
    ensure!(
        &normalized == cut,
        "Slip changed outside the selected source trim"
    );
    authorize_edit(cut, &after)?;
    Ok(after)
}

fn check_clock(cut: &Timeline, expected_source: [[u64; 2]; 3]) -> Result<()> {
    cut.validate()?;
    ensure!(
        (cut.base.width, cut.base.height, cut.base.fps) == (WIDTH, HEIGHT, FPS)
            && cut.duration_ms() == 1_000
            && cut.base.clips.len() == 3
            && cut.audio.len() == 1,
        "Expected the frozen 1s Native Portable model"
    );
    let proof = if let Some(native) = &cut.native_v1 {
        native.clone()
    } else {
        NativeV1::from_legacy(cut)?
    };
    let expected = (0..3)
        .map(|index| NativeSpan {
            id: index as u64 + 1,
            start: PROGRAMME[index][0],
            end: PROGRAMME[index][1],
            source_in: expected_source[index][0],
            source_out: expected_source[index][1],
        })
        .collect::<Vec<_>>();
    ensure!(
        proof.spans()? == expected,
        "Unexpected exact physical/Program spans"
    );
    let a1 = &cut.audio[0];
    ensure!(
        (
            a1.id,
            a1.track,
            a1.source_duration_ms,
            a1.start_ms,
            a1.in_ms,
            a1.out_ms
        ) == (4, 0, 2_000, 50, 200, 1_100)
            && a1.gain == 0.75
            && cut
                .base
                .clips
                .iter()
                .all(|clip| { clip.media == cut.base.clips[0].media && !clip.media.has_audio })
            && cut.detached_audio.is_empty(),
        "Expected one common silent VID and independent untouched A1"
    );
    Ok(())
}
