//! Exercise the real saved-sibling BranchStore and the emitted physical
//! pictures for one existing Echo ramp end. No renderer-derived oracle.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_echo_end::EchoEndChoice,
    branches_echo_end_source::verify_echo_end_source,
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 96;
const HEIGHT: usize = 64;
const Y: usize = WIDTH * HEIGHT;
const FRAME: usize = Y * 3 / 2;
const START: u16 = 137;
const PARENT_END: u16 = 1000;
const TAKE_END: u16 = 300;
const LAG: usize = 2;
const LENGTH: usize = 7;

fn ff(tools: &MediaTools) -> Command {
    let mut child = command(tools.ffmpeg());
    child.args([
        "-v",
        "error",
        "-nostdin",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    child
}

fn read(command: &mut Command) -> Result<Vec<u8>> {
    let out = command
        .output()
        .with_context(|| format!("start {command:?}"))?;
    ensure!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn authored_luma(n: usize, x: usize, y: usize) -> u8 {
    if !(5..HEIGHT - 5).contains(&y) && (4..84).contains(&x) {
        let c = (x - 4) / 4;
        let white = match c {
            0 | 19 => true,
            1 | 18 => false,
            2..=9 => n & (1 << (c - 2)) != 0,
            10..=17 => n & (1 << (c - 10)) == 0,
            _ => unreachable!(),
        };
        return if white { 216 } else { 23 };
    }
    (34 + (73 * n + (x * 5 + y * 3 + x * y % 43) % 29) % 165) as u8
}

fn ordinal(frame: &[u8]) -> usize {
    let mut ids = [0; 2];
    for (n, y) in ids.iter_mut().zip([2, HEIGHT - 3]) {
        let white = |c: usize| frame[y * WIDTH + 6 + 4 * c] >= 128;
        assert!(white(0) && !white(1) && !white(18) && white(19));
        for bit in 0..8 {
            assert_ne!(white(bit + 2), white(bit + 10));
            *n |= usize::from(white(bit + 2)) << bit;
        }
    }
    assert_eq!(ids[0], ids[1]);
    ids[0]
}

fn source(tools: &MediaTools, target: &Path, fps: usize) -> Result<()> {
    let mut child = ff(tools)
        .args(["-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "96x64", "-framerate"])
        .arg(fps.to_string())
        .args([
            "-i", "pipe:0",
            "-vf", "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-an", "-c:v", "libx264", "-threads:v", "1", "-preset", "ultrafast", "-qp", "0", "-bf", "0",
            "-x264-params", "colorprim=bt709:transfer=bt709:colormatrix=bt709",
            "-video_track_timescale", "120000", "-movflags", "+write_colr",
            "-color_range", "tv", "-color_primaries", "bt709", "-color_trc", "bt709",
            "-colorspace", "bt709",
        ])
        .arg(target)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut write = child.stdin.take().context("raw input pipe")?;
    let mut frame = vec![0; FRAME];
    frame[Y..Y + Y / 4].fill(119);
    frame[Y + Y / 4..].fill(137);
    for n in 0..3 * fps / 2 {
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                frame[y * WIDTH + x] = authored_luma(n, x, y);
            }
        }
        write.write_all(&frame)?;
    }
    drop(write);
    let status = child.wait_with_output()?;
    ensure!(
        status.status.success(),
        "source: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    Ok(())
}

fn raw(tools: &MediaTools, path: &Path, n: usize) -> Result<Vec<u8>> {
    let bytes = read(ff(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(bytes.len(), n * FRAME);
    Ok(bytes)
}

fn num(v: &Value) -> u128 {
    v.as_u64()
        .map(u128::from)
        .or_else(|| v.as_str().and_then(|v| v.parse().ok()))
        .unwrap_or_else(|| panic!("expected unsigned clock number {v}"))
}

fn probe_clock(tools: &MediaTools, file: &Path, fps: usize, count: usize) -> Result<()> {
    let ffprobe = tools.ffmpeg().canonicalize()?.with_file_name("ffprobe");
    let doc: Value=serde_json::from_slice(&read(
        command(&ffprobe).args([
            "-v", "error", "-select_streams", "v:0", "-show_frames", "-show_packets",
            "-show_streams", "-show_entries",
            "stream=start_pts,time_base,duration_ts:frame=pts,best_effort_timestamp,duration,pkt_duration:packet=pts,duration",
            "-of", "json",
        ]).arg(file)
    )?)?;
    let stream = &doc["streams"][0];
    assert_eq!(num(&stream["start_pts"]), 0);
    let (a, b) = stream["time_base"]
        .as_str()
        .context("video clock")?
        .split_once('/')
        .context("rational clock")?;
    let (a, b): (u128, u128) = (a.parse()?, b.parse()?);
    let scaled = a * fps as u128;
    assert!(a > 0 && b > 0);
    assert_eq!(num(&stream["duration_ts"]) * scaled, b * count as u128);
    let mut packet_pts = Vec::new();
    let mut i = 0;
    for row in doc["packets_and_frames"]
        .as_array()
        .context("real packet/picture table")?
    {
        let p = num(&row["pts"]) * scaled;
        let dur = row
            .get("duration")
            .or_else(|| row.get("pkt_duration"))
            .context("physical duration")?;
        assert_eq!(num(dur) * scaled, b);
        match row["type"].as_str() {
            Some("packet") => packet_pts.push(p),
            Some("frame") => {
                assert_eq!(p, i as u128 * b);
                assert_eq!(num(&row["best_effort_timestamp"]) * scaled, p);
                i += 1;
            }
            other => panic!("unexpected FFprobe row {other:?}"),
        }
    }
    packet_pts.sort_unstable();
    assert_eq!(i, count);
    assert_eq!(
        packet_pts,
        (0..count).map(|p| p as u128 * b).collect::<Vec<_>>()
    );
    Ok(())
}

fn shot(t: &Timeline, chosen: u64, final_mix: u16) -> Result<Timeline> {
    let mut other = t.clone();
    let mut stroke = t.temporal_strokes_for(chosen)[0].clone();
    let TemporalMode::FrameEcho {
        mix_end_permille, ..
    } = &mut stroke.mode
    else {
        unreachable!("one existing ramp")
    };
    *mix_end_permille = Some(final_mix);
    other.set_temporal_strokes(chosen, vec![stroke])?;
    Ok(other)
}

fn history(store: &BranchStore) -> Result<BTreeMap<OsString, Vec<u8>>> {
    let mut revisions = BTreeMap::new();
    for x in fs::read_dir(store.directory())? {
        let x = x?;
        if x.path().extension().and_then(|n| n.to_str()) == Some("kbranch") {
            revisions.insert(x.file_name(), fs::read(x.path())?);
        }
    }
    Ok(revisions)
}

fn render(tools: &MediaTools, t: &Timeline, file: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(t)
    };
    render_with_settings(tools, t, file, &settings, |_| {})
}

fn expected(current: u8, donor: u8, k: usize, end: u16) -> u8 {
    // Independent exact integer fraction; rounding stage 1 is permille,
    // stage 2 is the final sample code. Full strength and a hard circle.
    fn nearest(a: u32, b: u32) -> u32 {
        a / b + u32::from(a % b * 2 >= b)
    }
    let distance = (LENGTH - 1) as u32;
    let mix = nearest(
        u32::from(START) * (distance - k as u32) + u32::from(end) * k as u32,
        distance,
    );
    nearest(
        u32::from(current) * (1000 - mix) + u32::from(donor) * mix,
        1000,
    ) as u8
}

#[test]
fn branch_echo_end_takes_only_the_existing_key_and_renders_incoming_pictures() -> Result<()> {
    let tools = MediaTools::discover()?;
    let tmp = tempfile::tempdir()?;
    for fps in [24usize, 60, 120] {
        let d = tmp.path().join(format!("{fps}p"));
        fs::create_dir(&d)?;
        let video = d.join("Synthetic guarded ramp.mov");
        source(&tools, &video, fps)?;
        probe_clock(&tools, &video, fps, 3 * fps / 2)?;
        let original = raw(&tools, &video, 3 * fps / 2)?;
        for (i, picture) in original.chunks_exact(FRAME).enumerate() {
            assert_eq!(ordinal(picture), i);
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    assert_eq!(picture[y * WIDTH + x], authored_luma(i, x, y));
                }
            }
        }

        let wav = d.join("Independent A1.wav");
        read(
            ff(&tools)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=0.1*sin(2*PI*449*t)|0.1*cos(2*PI*557*t):s=48000:d=0.5",
                    "-c:a",
                    "pcm_s16le",
                ])
                .arg(&wav),
        )?;
        let sound_bytes = fs::read(&wav)?;
        let video_bytes = fs::read(&video)?;

        let mut base = Timeline::default();
        (base.base.width, base.base.height, base.base.fps) =
            (WIDTH as u32, HEIGHT as u32, fps as u32);
        let id = base.append_video(tools.probe(&video)?)?;
        base.trim_video(0, 250, 1250)?;
        let audio_id = base.fresh_id()?;
        base.audio.push(AudioClip {
            id: audio_id,
            path: wav.clone(),
            source_duration_ms: 500,
            in_ms: 40,
            out_ms: 400,
            start_ms: 200,
            gain: 0.6,
            track: 0,
        });
        let start = fps / 4 + LAG;
        let end = start + LENGTH;
        let stroke_id = 137;
        base.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                id: stroke_id,
                start_ms: (start * 1000 / fps) as u64,
                end_ms: (end * 1000).div_ceil(fps) as u64,
                mode: TemporalMode::FrameEcho {
                    fps: fps as u32,
                    start_frame: start as u64,
                    end_frame: end as u64,
                    delay_frames: LAG as u8,
                    mix_permille: START,
                    mix_end_permille: Some(PARENT_END),
                },
                points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                radius: 0.25,
                feather: 0.0,
                strength: 1.0,
            }],
        )?;
        let project = d.join("Shared edit.kadrs");
        base.save(&project)?;
        let project_bytes = fs::read(&project)?;
        let store = BranchStore::for_project(&project)?;
        let ancestor = store.snapshot("Ordinary shared parent", &base)?;
        let current = store.snapshot_echo_end_child("Current end 1000", &base, ancestor.id, id)?;
        let incoming = shot(&base, id, TAKE_END)?;
        let target =
            store.snapshot_echo_end_child("Incoming end 300", &incoming, ancestor.id, id)?;

        let ready = store.prepare_echo_end_sibling(current.id, target.id, &base, id)?;
        assert_eq!(
            (ready.base().id, ready.current().id, ready.incoming().id),
            (ancestor.id, current.id, target.id)
        );
        assert_eq!(ready.review().values(), [PARENT_END, PARENT_END, TAKE_END]);
        assert_eq!(
            (
                ready.review().clip_id(),
                ready.review().stroke_id(),
                ready.review().fps()
            ),
            (id, stroke_id, fps as u32)
        );
        assert_eq!(
            ready.review().source_path().as_os_str(),
            base.base.clips[0].media.path.as_os_str()
        );
        assert!(ready.review().can_take());
        let cancel = AtomicBool::new(false);
        let witness = verify_echo_end_source(&tools, ready.review(), &base, &cancel)?;

        let history_before = history(&store)?;
        assert_eq!(history_before.len(), 3);
        assert!(store
            .commit_echo_end_sibling(&ready, &base, EchoEndChoice::KeepCurrent, &witness)?
            .is_none());
        assert_eq!(history(&store)?, history_before);
        assert_eq!(fs::read(&project)?, project_bytes);
        let merged = store
            .commit_echo_end_sibling(&ready, &base, EchoEndChoice::TakeIncoming, &witness)?
            .context("one effective endpoint change")?;
        assert_eq!(merged.timeline, incoming);
        assert_eq!(merged.timeline.audio, base.audio);
        assert_eq!(merged.timeline.video_spans(), base.video_spans());
        assert_eq!(store.load(merged.safety_revision.id)?.1, base);
        let mut after = history(&store)?;
        assert_eq!(after.len(), 4);
        after.retain(|name, _| history_before.contains_key(name));
        assert_eq!(after, history_before);
        assert_eq!(fs::read(&project)?, project_bytes);
        assert_eq!(fs::read(&video)?, video_bytes);
        assert_eq!(fs::read(&wav)?, sound_bytes);

        if fps == 24 {
            let alternative = shot(&base, id, 655)?;
            let side = store.snapshot_echo_end_child(
                "Current differs 655",
                &alternative,
                ancestor.id,
                id,
            )?;
            let conflict = store.prepare_echo_end_sibling(side.id, target.id, &alternative, id)?;
            assert_eq!(conflict.review().values(), [PARENT_END, 655, TAKE_END]);
            assert!(!conflict.review().can_take());
            let witness = verify_echo_end_source(&tools, conflict.review(), &alternative, &cancel)?;
            let before = history(&store)?;
            assert!(store
                .commit_echo_end_sibling(
                    &conflict,
                    &alternative,
                    EchoEndChoice::TakeIncoming,
                    &witness
                )
                .is_err());
            assert!(store
                .commit_echo_end_sibling(
                    &conflict,
                    &alternative,
                    EchoEndChoice::KeepCurrent,
                    &witness
                )?
                .is_none());
            assert_eq!(history(&store)?, before);
            assert_eq!(fs::read(&project)?, project_bytes);
        }

        let adopted_file = d.join("Adopted copy.kadrs");
        let incoming_file = d.join("Expected incoming.kadrs");
        merged.timeline.save(&adopted_file)?;
        incoming.save(&incoming_file)?;
        let exact = fs::read(&adopted_file)?;
        assert_eq!(exact, fs::read(incoming_file)?);
        let mut model: Value = serde_json::from_slice(&exact)?;
        assert_eq!(model["version"], 54);
        let slot = id.to_string();
        let value = &mut model["timeline"]["temporal_strokes"][&slot][0]["mode"]["FrameEcho"]
            ["mix_end_permille"];
        assert_eq!(*value, TAKE_END);
        *value = PARENT_END.into();
        assert_eq!(
            model,
            serde_json::from_slice::<Value>(&project_bytes)?,
            "only the one persisted field changed"
        );
        let adopted = Timeline::load(&adopted_file)?;

        let a = d.join("Current.mp4");
        let b = d.join("Incoming.mp4");
        let c = d.join("Adopted.mp4");
        render(&tools, &base, &a)?;
        render(&tools, &incoming, &b)?;
        render(&tools, &adopted, &c)?;
        assert_eq!(
            fs::read(&b)?,
            fs::read(&c)?,
            "real incoming and adopted MP4 bytes"
        );
        for file in [&a, &b, &c] {
            probe_clock(&tools, file, fps, fps)?;
        }
        let (before, after) = (raw(&tools, &a, fps)?, raw(&tools, &c, fps)?);
        let trim = fps / 4;
        let mut changed = 0;
        for i in 0..fps {
            let n = trim + i;
            let (live, take) = (
                &before[i * FRAME..(i + 1) * FRAME],
                &after[i * FRAME..(i + 1) * FRAME],
            );
            assert_eq!((ordinal(live), ordinal(take)), (n, n));
            if !(start..end).contains(&n) {
                assert_eq!(live, take, "outside the ramp interval at {fps}/{i}");
                continue;
            }
            let now = &original[n * FRAME..(n + 1) * FRAME];
            let past = &original[(n - LAG) * FRAME..(n - LAG + 1) * FRAME];
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    let j = y * WIDTH + x;
                    let roi = (x as f64 + 0.5 - 48.0).powi(2) + (y as f64 + 0.5 - 32.0).powi(2)
                        < 16.0_f64.powi(2);
                    if roi {
                        assert_eq!(
                            live[j],
                            expected(now[j], past[j], n - start, PARENT_END),
                            "{fps}/{i}/{x}/{y} current ROI"
                        );
                        assert_eq!(
                            take[j],
                            expected(now[j], past[j], n - start, TAKE_END),
                            "{fps}/{i}/{x}/{y} adopted ROI"
                        );
                        changed += usize::from(live[j] != take[j]);
                    } else {
                        assert_eq!(live[j], take[j], "{fps}/{i}/{x}/{y} outside ROI");
                    }
                }
            }
            assert_eq!(&live[Y..], &take[Y..], "constant authored chroma");
        }
        assert_eq!(changed, 4_872, "observed physically changed ROI codes");
        eprintln!("Branches Echo endpoint {fps}p: {fps} exact input identities/Program packet+picture PTS, {changed} expected changed ROI codes, one protected safety checkpoint, Incoming & adopted complete MP4 match");
    }
    Ok(())
}
