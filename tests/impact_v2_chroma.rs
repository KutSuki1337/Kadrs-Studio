//! Actual programme composition and MP4 export proof. The picture is
//! losslessly encoded here to measure native yuv420p samples exactly.
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    impact_v2::{ImpactChroma, ImpactChromaDirection},
    media::MediaTools,
    timeline::Timeline,
};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, process::Command};

const WIDTH: usize = 64;
const HEIGHT: usize = 32;
const AREA: usize = WIDTH * HEIGHT;
const STRIDE: usize = AREA * 3 / 2;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-threads", "1"]);
    cmd
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let output = cmd
        .output()
        .unwrap_or_else(|error| panic!("{cmd:?}: {error}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn fixture(tools: &MediaTools, path: &Path) {
    run(ffmpeg(tools).args([
        "-filter_threads","1",
        "-f","lavfi","-i",
        "nullsrc=s=64x32:r=120:d=1,format=yuv420p,geq=lum='64+X+Y+mod(N,21)':cb='32+6*X+Y':cr='210-5*X-Y'",
        "-f","lavfi","-i",
        "aevalsrc=exprs='0.2*sin(2*PI*331*t)|0.21*sin(2*PI*723*t)':s=48000:d=1:c=stereo",
        "-c:v","libx264","-crf","0","-threads:v","1","-pix_fmt","yuv420p",
        "-video_track_timescale","120","-c:a","aac","-b:a","256k",
    ]).arg(path));
}

fn dump(tools: &MediaTools, path: &Path, video: bool) -> Vec<u8> {
    let mut cmd = ffmpeg(tools);
    cmd.arg("-i").arg(path);
    if video {
        cmd.args([
            "-map",
            "0:v:0",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
        ]);
    } else {
        cmd.args(["-map", "0:a:0", "-c:a", "pcm_f32le", "-f", "f32le"]);
    }
    run(cmd.arg("pipe:1"))
}

fn clock(tools: &MediaTools, path: &Path, fps: u32) {
    let binary = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let data = run(Command::new(binary)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,duration_ts:frame=best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(path));
    let value: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(value["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(value["streams"][0]["duration_ts"], fps);
    let frames = value["frames"].as_array().unwrap();
    assert_eq!(frames.len(), fps as usize);
    for (n, frame) in frames.iter().enumerate() {
        assert_eq!(frame["best_effort_timestamp"], n as u64);
    }
}

#[test]
fn actual_chroma_export_has_untouched_luma_pts_and_flash_duck_sync() {
    let tools = MediaTools::discover().expect("local FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("original.mp4");
    fixture(&tools, &source);
    let mut timeline = Timeline::default();
    timeline.base.width = WIDTH as u32;
    timeline.base.height = HEIGHT as u32;
    timeline.base.fps = 120;
    timeline
        .append_video(tools.probe(&source).unwrap())
        .unwrap();
    assert_eq!(timeline.duration_ms(), 1000);
    let pulse = ImpactPulse {
        id: 1000,
        peak_sample: 23_819,
        attack_samples: 2927,
        hold_samples: 2019,
        decay_samples: 5129,
        intensity: 0.73,
        flash: 0.36,
        duck: 0.5,
    };
    let after_canvas = ImpactPulse {
        id: 1001,
        peak_sample: 47_000,
        attack_samples: 0,
        hold_samples: 1200,
        decay_samples: 1200,
        intensity: 1.0,
        flash: 0.0,
        duck: 0.0,
    };
    let pulses = vec![pulse, after_canvas];
    timeline.set_impact_pulses(pulses.clone()).unwrap();
    let mut active = timeline.clone();
    let offset = -536;
    active
        .set_impact_state(
            pulses.clone(),
            BTreeMap::from([(
                pulse.id,
                ImpactChroma {
                    amount: 12,
                    direction: ImpactChromaDirection::Left,
                    offset_samples: offset,
                },
            )]),
        )
        .unwrap();
    let mut skipped = timeline.clone();
    skipped
        .set_impact_state(
            pulses,
            BTreeMap::from([(
                after_canvas.id,
                ImpactChroma {
                    amount: 12,
                    direction: ImpactChromaDirection::Right,
                    offset_samples: 9_600,
                },
            )]),
        )
        .unwrap();
    for fps in [24, 60, 120] {
        let settings = ExportSettings {
            fps,
            video_rate: VideoRate::Crf(0),
            ..ExportSettings::from_timeline(&timeline)
        };
        let a = dir.path().join(format!("v1-{fps}.mp4"));
        let b = dir.path().join(format!("signed-{fps}.mp4"));
        let c = dir.path().join(format!("outside-{fps}.mp4"));
        for (cut, out) in [(&timeline, &a), (&active, &b), (&skipped, &c)] {
            render_with_settings(&tools, cut, out, &settings, |_| {})
                .unwrap_or_else(|e| panic!("{out:?}: {e:#}"));
            clock(&tools, out, fps);
        }
        assert_eq!(
            std::fs::read(&a).unwrap(),
            std::fs::read(&c).unwrap(),
            "wholly outside stage must not change a legacy export"
        );
        assert_eq!(
            dump(&tools, &a, false),
            dump(&tools, &b, false),
            "chroma affected decoded Flash/Duck programme AAC"
        );
        let old = dump(&tools, &a, true);
        let new = dump(&tools, &b, true);
        assert_eq!(old.len(), STRIDE * fps as usize);
        assert_eq!(new.len(), old.len());
        let mut changed = 0;
        for (n, (a, b)) in old
            .chunks_exact(STRIDE)
            .zip(new.chunks_exact(STRIDE))
            .enumerate()
        {
            let t =
                n as f64 * 48_000.0 / f64::from(fps) - f64::from(offset) - pulse.peak_sample as f64;
            let weight = if t < 0.0 {
                1.0 + t / f64::from(pulse.attack_samples)
            } else {
                1.0 - (t - f64::from(pulse.hold_samples)).max(0.0) / f64::from(pulse.decay_samples)
            };
            let shift =
                (weight.clamp(0.0, 1.0) * f64::from(pulse.intensity) * 12.0).floor() as usize;
            assert_eq!(a[..AREA], b[..AREA], "luma/old flash changed at {fps}/{n}");
            if shift == 0 {
                assert_eq!(a, b, "outside nonzero shift: {fps}/{n}");
            } else {
                assert_ne!(a, b, "effect failed to change chroma in {fps}/{n}");
                changed += 1;
                for (a, b) in a[AREA..]
                    .chunks_exact(WIDTH / 2)
                    .zip(b[AREA..].chunks_exact(WIDTH / 2))
                {
                    for (x, &sample) in b.iter().enumerate() {
                        assert_eq!(
                            sample,
                            a[(x + shift).min(WIDTH / 2 - 1)],
                            "clamped Cb/Cr mismatch at {fps}/{n}, x={x}"
                        );
                    }
                }
            }
        }
        assert!(changed > 0);
    }
}
