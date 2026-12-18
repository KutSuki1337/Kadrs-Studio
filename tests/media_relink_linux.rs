//! Real ordinary compositor invariance across a deliberately re-located,
//! exact-byte source and independently preserved A1. This is not the GUI
//! or production witness's own unit test.
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    media_relink_identity::RelinkPin,
    media_relink_source::{measure_relink_source, require_missing_original},
    timeline::{AudioClip, Timeline},
    track_locks::authorize_edit,
};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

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
fn physical_same_byte_relink_exact_24_60_120_and_wrong_same_size_refusal() -> Result<()> {
    let tools = MediaTools::discover()?;
    let running = AtomicBool::new(false);
    for fps in [24, 60, 120] {
        let d = tempfile::tempdir()?;
        let p = d.path().join("Папка исходника");
        fs::create_dir(&p)?;
        let old = p.join("Исходный клип.mov");
        let right = d.path().join("Сосед.mov");
        let new = d.path().join("Возвращённый оригинал • кадры.mov");
        let wrong = d.path().join("Разные байты равного размера.mov");
        let a1 = d.path().join("Отдельная A1.wav");
        mov(&tools, &old, fps, false)?;
        mov(&tools, &right, fps, true)?;
        run(ff(&tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.11*sin(2*PI*337*t)|0.08*sin(2*PI*255*t):s=48000:d=2",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&a1))?;
        let before = fs::read(&old)?;
        fs::copy(&old, &new)?;
        let mut different = before.clone();
        // Byte identity is stricter than visual/audio similarity. Keep the
        // complete original except a non-header byte in a real media packet.
        let i = different.len() / 2;
        different[i] ^= 1;
        fs::write(&wrong, &different)?;
        let mut t = Timeline::default();
        t.base.width = 96;
        t.base.height = 64;
        t.base.fps = fps;
        let id = t.append_video(tools.probe(&old)?)?;
        t.trim_video(0, 125, 875)?;
        t.append_video(tools.probe(&right)?)?;
        t.audio.push(AudioClip {
            id: 3,
            path: a1,
            source_duration_ms: 2000,
            in_ms: 50,
            out_ms: 1450,
            start_ms: 50,
            gain: 0.59,
            track: 0,
        });
        t.validate()?;
        let old_legacy = d.path().join("ordinary.kadrs");
        t.save(&old_legacy)?;
        let b = d.path().join("ordinary.mp4");
        render(&tools, &t, &b, None)?;
        verify_media(&tools, &b, fps)?;
        let proof = measure_relink_source(&old, &running)?;
        let pin = RelinkPin {
            clip_id: id,
            fingerprint: proof.fingerprint().clone(),
        };
        drop(proof);
        t.set_source_relink_pin(Some(pin.clone()))?;
        let saved = d.path().join("Заранее закреплённый.kadrs");
        t.save(&saved)?;
        let saved_bytes = fs::read(&saved)?;
        let pngless = d.path().join("pinned-original.mp4");
        render(&tools, &t, &pngless, None)?;
        assert_eq!(fs::read(&b)?, fs::read(&pngless)?);
        fs::remove_file(&old)?;
        fs::remove_dir(&p)?;
        require_missing_original(&old)?;
        let t = Timeline::load(&saved)?;
        let no = d.path().join("must-not-exist.mp4");
        assert!(render(&tools, &t, &no, None).is_err() && !no.exists());
        let bad = measure_relink_source(&wrong, &running)?;
        assert_eq!(bad.fingerprint().bytes, pin.fingerprint.bytes);
        assert_ne!(bad.fingerprint().sha256, pin.fingerprint.sha256);
        let mut proposed = t.clone();
        assert!(proposed
            .apply_source_relink(id, &old, bad.fingerprint(), wrong)
            .is_err());
        assert_eq!(proposed, t);
        let good = measure_relink_source(&new, &running)?;
        assert_eq!(good.fingerprint(), &pin.fingerprint);
        let mut other = t.clone();
        other.base.clips[0].media.path = new.clone();
        assert!(authorize_edit(&t, &other).is_err());
        proposed.apply_source_relink(id, &old, good.fingerprint(), new.clone())?;
        proposed.validate()?;
        assert_eq!(proposed, other);
        assert_eq!(fs::read(&saved)?, saved_bytes);
        let recovered = d.path().join("recovered.mp4");
        render(&tools, &proposed, &recovered, None)?;
        assert_eq!(fs::read(&b)?, fs::read(&recovered)?);
        let mutated = d.path().join("custom-output-fps.mp4");
        render(&tools, &proposed, &mutated, Some(30))?;
        verify_media(&tools, &mutated, 30)?;

        // Copy via the production Portable writer, then remove even the
        // approved relocated original. It must not point to old directories.
        let portable = d.path().join("Portable snapshot");
        let packed = write_portable_copy(&proposed, &portable, &running)?;
        verify_portable_copy(&portable, &running)?;
        drop(good);
        fs::write(&new, &different)?;
        assert!(render(&tools, &proposed, &no, None).is_err() && !no.exists());
        fs::remove_file(&new)?;
        let p = Timeline::load(&packed.project_file)?;
        assert_eq!(p.source_relink_pin.as_ref(), Some(&pin));
        let replay = d.path().join("portable.mp4");
        render(&tools, &p, &replay, None)?;
        assert_eq!(fs::read(&b)?, fs::read(&replay)?);
        assert!(!old.exists() && !new.exists());
        assert_eq!(fs::read(&saved)?, saved_bytes);
    }
    running.store(true, Ordering::Release);
    Ok(())
}
