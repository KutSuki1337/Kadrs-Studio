//! Lead independent physical regression for a real post-Split source group.
//! Preserve the 0.66 single-source integration regression unchanged.
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    media_relink_group_source::prove_relink_group_candidate,
    media_relink_identity::RelinkGroupPin,
    media_relink_source::{measure_relink_source, require_missing_original},
    timeline::{AudioClip, Timeline},
    track_locks::authorize_edit,
};
use serde_json::Value;
use std::{fs, path::Path, process::Command, sync::atomic::AtomicBool};

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("start {cmd:?}"))?;
    ensure!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn ff(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn mov(tools: &MediaTools, f: &Path, fps: u32, neighbor: bool) -> Result<()> {
    let start = if neighbor { 160 } else { 65 };
    let sound = if neighbor { 997 } else { 731 };
    let vf = format!(
        "nullsrc=s=96x64:r={fps}:d=1,geq=lum='if(between(Y,4,12),if(lt(X,8),220,if(gte(X,88),24,24+196*mod(floor(N/pow(2,floor(X/8)-1)),2))),{start}+mod(N*3+floor(X/3)+floor(Y/4),45))':cb=98:cr=152"
    );
    let af = format!("aevalsrc=0.32*sin(2*PI*{sound}*t)|0.14*sin(2*PI*463*t):s=48000:d=1");
    run(ff(tools)
        .args(["-f", "lavfi", "-i", &vf, "-f", "lavfi", "-i", &af])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads:v",
            "1",
            "-crf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "pcm_s16le",
            "-movie_timescale",
            "48000",
        ])
        .arg(f))?;
    Ok(())
}

fn render(tools: &MediaTools, cut: &Timeline, out: &Path, override_fps: Option<u32>) -> Result<()> {
    let mut s = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(cut)
    };
    if let Some(fps) = override_fps {
        s.fps = fps;
    }
    render_with_settings(tools, cut, out, &s, |_| {})
}

fn verify_media(tools: &MediaTools, path: &Path, fps: u32) -> Result<()> {
    let probe = tools.ffmpeg().with_file_name("ffprobe");
    let data: Value = serde_json::from_slice(&run(Command::new(probe)
        .args(["-v","error","-show_streams","-show_packets","-show_entries",
            "stream=index,codec_type,avg_frame_rate,time_base,duration_ts,sample_rate,channels:packet=stream_index,pts,dts,duration","-of","json"])
        .arg(path))?)?;
    let streams = data["streams"].as_array().context("output streams")?;
    let v = streams
        .iter()
        .find(|v| v["codec_type"] == "video")
        .context("video")?;
    let a = streams
        .iter()
        .find(|v| v["codec_type"] == "audio")
        .context("audio")?;
    assert_eq!(v["time_base"], format!("1/{fps}"));
    assert_eq!(v["avg_frame_rate"], format!("{fps}/1"));
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(a["channels"], 2);
    assert_eq!(a["sample_rate"], "48000");
    let n = v["duration_ts"].as_i64().context("video duration")?;
    let end = a["duration_ts"].as_i64().context("audio duration")?;
    assert_eq!(end * i64::from(fps), n * 48000);
    let mut pts = Vec::new();
    let mut expected_audio = -1024;
    for packet in data["packets"].as_array().context("packets")? {
        let time = packet["pts"].as_i64().context("packet origin")?;
        let duration = packet["duration"].as_i64().context("packet duration")?;
        if packet["stream_index"] == v["index"] {
            pts.push(time);
        } else {
            assert_eq!(packet["stream_index"], a["index"]);
            assert_eq!(time, expected_audio);
            expected_audio += duration;
        }
    }
    pts.sort_unstable();
    assert_eq!(pts, (0..n).collect::<Vec<_>>());
    assert_eq!(expected_audio, end);
    Ok(())
}

#[test]
fn split_group_relinks_every_path_as_one_exact_media_set_at_24_60_120() -> Result<()> {
    let tools = MediaTools::discover()?;
    let go = AtomicBool::new(false);
    for fps in [24u32, 60, 120] {
        let d = tempfile::tempdir()?;
        let dir = d.path().join("Оригинальная папка");
        fs::create_dir(&dir)?;
        let old = dir.join("Разделяемый.mov");
        let adjacent = d.path().join("Отдельный V1.mov");
        let new = d.path().join("Один новый • путь ★.mov");
        let wrong = d.path().join("Тот же размер · другой файл.mov");
        let a1 = d.path().join("Своя A1.wav");
        mov(&tools, &old, fps, false)?;
        mov(&tools, &adjacent, fps, true)?;
        run(ff(&tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.13*sin(2*PI*587*t)|0.08*sin(2*PI*389*t):s=48000:d=2",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&a1))?;
        let original_bytes = fs::read(&old)?;
        fs::copy(&old, &new)?;
        // Same sized fixture with an unrelated byte in the ISO file. It
        // must fail based on bytes; decoding does not stand in for identity.
        let mut different = original_bytes.clone();
        let middle = different.len() / 2;
        different[middle] ^= 1;
        fs::write(&wrong, &different)?;
        let mut t = Timeline::default();
        t.base.width = 96;
        t.base.height = 64;
        t.base.fps = fps;
        let left = t.append_video(tools.probe(&old)?)?;
        let neighbor = t.append_video(tools.probe(&adjacent)?)?;
        t.trim_video(0, 125, 875)?;
        let right_of_first = t.split_video(0, 375)?;
        let right_of_second = t.split_video(1, 625)?;
        assert_eq!(
            t.base.clips.iter().map(|x| x.id).collect::<Vec<_>>(),
            vec![left, right_of_first, right_of_second, neighbor]
        );
        t.set_gap_before(neighbor, 250)?;
        t.audio.push(AudioClip {
            id: 5,
            path: a1,
            source_duration_ms: 2000,
            in_ms: 50,
            out_ms: 1850,
            start_ms: 100,
            gain: 0.57,
            track: 0,
        });
        t.validate()?;
        let (raw, ids) = t.source_relink_group_targets(right_of_first)?;
        assert_eq!(raw.as_os_str(), old.as_os_str());
        assert_eq!(ids, vec![left, right_of_first, right_of_second]);
        let baseline = d.path().join("Exact actual post-split.mp4");
        render(&tools, &t, &baseline, None)?;
        verify_media(&tools, &baseline, fps)?;

        let proof = measure_relink_source(&old, &go)?;
        let pin = RelinkGroupPin {
            clip_ids: ids.clone(),
            fingerprint: proof.fingerprint().clone(),
        };
        drop(proof);
        t.set_source_relink_group_pin(Some(pin.clone()))?;
        let wire = d.path().join("Заранее сохранённая группа.kadrs");
        t.save(&wire)?;
        let v42 = fs::read(&wire)?;
        assert_eq!(serde_json::from_slice::<Value>(&v42)?["version"], 42);
        let before = d.path().join("Pinned still present.mp4");
        render(&tools, &t, &before, None)?;
        assert_eq!(fs::read(&before)?, fs::read(&baseline)?);

        fs::remove_file(&old)?;
        fs::remove_dir(&dir)?;
        require_missing_original(&old)?;
        let t = Timeline::load(&wire)?;
        let no = d.path().join("must-not-exist.mp4");
        assert!(render(&tools, &t, &no, None).is_err() && !no.exists());
        assert!(prove_relink_group_candidate(&old, &wrong, &pin, &go).is_err());
        let good = prove_relink_group_candidate(&old, &new, &pin, &go)?;
        assert_eq!(good.fingerprint(), &pin.fingerprint);

        let mut after = t.clone();
        assert!(after
            .apply_source_relink_group(&old, &ids[..2], good.fingerprint(), new.clone())
            .is_err());
        assert_eq!(after, t);
        assert!(after
            .apply_source_relink_group(&old, &ids, good.fingerprint(), adjacent.clone())
            .is_err());
        assert_eq!(after, t);
        let mut proposed = t.clone();
        for c in &mut proposed.base.clips {
            if ids.contains(&c.id) {
                c.media.path = new.clone();
            }
        }
        assert!(authorize_edit(&t, &proposed).is_err());
        after.apply_source_relink_group(&old, &ids, good.fingerprint(), new.clone())?;
        after.validate()?;
        assert_eq!(after, proposed);
        assert_eq!(fs::read(&wire)?, v42);
        let after_mp4 = d.path().join("Exact batch restored.mp4");
        render(&tools, &after, &after_mp4, None)?;
        assert_eq!(fs::read(&baseline)?, fs::read(&after_mp4)?);
        let custom = d.path().join("Custom 30.mp4");
        render(&tools, &after, &custom, Some(30))?;
        verify_media(&tools, &custom, 30)?;

        let portable = d.path().join("Portable v42");
        let packed = write_portable_copy(&after, &portable, &go)?;
        assert_eq!(packed.assets, 3);
        verify_portable_copy(&portable, &go)?;
        drop(good);
        fs::write(&new, &different)?;
        assert!(render(&tools, &after, &no, None).is_err() && !no.exists());
        fs::remove_file(&new)?;
        let moved = Timeline::load(&packed.project_file)?;
        assert_eq!(moved.source_relink_group_pin.as_ref(), Some(&pin));
        let (actual, got_ids) = moved.source_relink_group_targets(right_of_second)?;
        assert!(actual.is_file() && actual.starts_with(&portable));
        assert_eq!(got_ids, ids);
        let final_mp4 = d.path().join("Portable exact.mp4");
        render(&tools, &moved, &final_mp4, None)?;
        assert_eq!(fs::read(&baseline)?, fs::read(&final_mp4)?);
        assert!(!old.exists() && !new.exists());
    }
    Ok(())
}
