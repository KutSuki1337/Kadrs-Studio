//! Exercise the actual editor A/B entry and ordinary export of a real
//! supported timeline, not a separately mocked displacement filter.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::{render_with_settings, render_with_settings_cancelable},
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    impact_preview::{impact_x_has_visible_frames, render_impact_x_ab},
    impact_x_displacement::ImpactXDisplacement,
    media::{command, MediaTools},
    timeline::Timeline,
};
use std::{fs, path::Path, sync::atomic::AtomicBool};

fn tagged_original(tools: &MediaTools, dst: &Path) -> Result<()> {
    let source = "nullsrc=s=160x96:r=24:d=2,format=yuv420p,geq=lum='35+mod(X*3+Y*2+N*7,165)':cb='73+mod(X+Y*2,109)':cr='81+mod(X*2+Y,109)'";
    let out = command(tools.ffmpeg())
        .args([
            "-nostdin", "-v", "error", "-filter_threads", "1",
            "-f", "lavfi", "-i", source,
            "-f", "lavfi", "-i",
            "aevalsrc=exprs='0.16*sin(2*PI*503*t)|0.22*sin(2*PI*719*t)':c=stereo:s=48000:d=2",
            "-map", "0:v:0", "-map", "1:a:0",
            "-vf", "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-qp", "0", "-threads:v", "1", "-preset", "ultrafast",
            "-bf", "0", "-video_track_timescale", "120000",
            "-c:a", "pcm_s16le", "-movflags", "+write_colr",
        ])
        .arg(dst)
        .output()
        .context("could not create own FFmpeg Impact X fixture")?;
    ensure!(
        out.status.success(),
        "test fixture encoding failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn actual_impact_x_editor_review_and_export_then_portable_ignore_the_old_path() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("Source — asymmetrical YUV and stereo.mov");
    tagged_original(&tools, &source)?;
    let mut before = Timeline::default();
    (before.base.width, before.base.height, before.base.fps) = (160, 96, 24);
    before.append_video(tools.probe(&source)?)?;
    before.set_impact_pulses(vec![ImpactPulse {
        id: 19,
        peak_sample: 36_000,
        attack_samples: 16_000,
        hold_samples: 3_200,
        decay_samples: 8_800,
        intensity: 0.75,
        flash: 0.18,
        duck: 0.32,
    }])?;
    let mut after = before.clone();
    after.set_impact_x_displacement(Some(ImpactXDisplacement::new(19, 100)?))?;
    assert!(!impact_x_has_visible_frames(&before)?);
    assert!(impact_x_has_visible_frames(&after)?);
    let cancel = AtomicBool::new(false);
    let review = render_impact_x_ab(&tools, &before, &after, &cancel)?;
    review.revalidate()?;
    assert_eq!(
        (
            review.frame.width,
            review.frame.height,
            review.frame.fps,
            review.frame.frame
        ),
        (160, 96, 24, 18)
    );
    assert_eq!(review.frame.before.len(), 160 * 96 * 4);
    assert_eq!(review.frame.after.len(), review.frame.before.len());
    assert_ne!(review.frame.before, review.frame.after);
    assert_eq!(before.impact_pulses, after.impact_pulses);

    // Non-X data cannot ride the reviewed candidate into Apply.
    let mut wrong = after.clone();
    wrong.impact_pulses[0].duck = 0.31;
    assert!(render_impact_x_ab(&tools, &before, &wrong, &cancel).is_err());

    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(&after)
    };
    let failed = dir.path().join("Must not exist.mp4");
    let wrong_size = ExportSettings {
        width: 128,
        ..settings
    };
    assert!(
        render_with_settings_cancelable(&tools, &after, &failed, &wrong_size, &cancel, |_| {},)
            .is_err()
    );
    assert!(!failed.exists());

    let expected = dir.path().join("Configured Full.mp4");
    render_with_settings(&tools, &after, &expected, &settings, |_| {})?;
    let authored = dir.path().join("Full-timeline.kadrs");
    after.save(&authored)?;
    let reopened = Timeline::load(&authored)?;
    assert_eq!(reopened, after);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&authored)?)?["version"],
        57
    );

    let start = dir.path().join("Pack");
    let end = dir.path().join("Relocated Ω");
    let origin = dir.path().join("Temporarily withheld own fixture.mov");
    assert_eq!(write_portable_copy(&reopened, &start, &cancel)?.assets, 1);
    fs::rename(&start, &end)?;
    fs::rename(&source, &origin)?;
    assert!(!source.exists());
    assert!(review.revalidate().is_err());
    let pack_project = verify_portable_copy(&end, &cancel)?;
    let portable = Timeline::load(&pack_project.project_file)?;
    assert_eq!(after.impact_x_displacement, portable.impact_x_displacement);
    assert_eq!(after.impact_pulses, portable.impact_pulses);
    let final_mp4 = dir.path().join("Moved Portable Full.mp4");
    render_with_settings(&tools, &portable, &final_mp4, &settings, |_| {})?;
    assert!(fs::read(&final_mp4)? == fs::read(&expected)?);
    Ok(())
}
