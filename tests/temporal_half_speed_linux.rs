//! Independent Linux Temporal Brush half-speed occurrence witness. Own tiny true-CFR
//! physical sources, independent donor/feather alpha arithmetic, actual
//! H.264/YUV420p and AAC, exact clock checks, scoped fail-closed state.
#![cfg(target_os = "linux")]
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::{self, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline},
    track_locks::Lane,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

const W: usize = 160;
const H: usize = 96;
const Y: usize = W * H;
const UV: usize = Y / 4;
const SZ: usize = Y + 2 * UV;
const PAIRS: usize = 108_000;
const RADIUS: f32 = 0.375;
const X0: f64 = 79.5;
const Y0: f64 = 35.5;
const OUTER_BITS: usize = 87;
const INNER_BITS: usize = 35;
const ARCS: [(f32, f32); 3] = [(0., 1.), (0.50, 0.75), (0., 1.)];
static RUN: AtomicBool = AtomicBool::new(false);

fn out(c: &mut Command) -> Vec<u8> {
    let o = c.output().unwrap_or_else(|e| panic!("{c:?}: {e}"));
    assert!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}
fn ff(t: &MediaTools) -> Command {
    let mut c = Command::new(t.ffmpeg());
    c.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}
fn probe(t: &MediaTools, p: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&out(Command::new(t.ffmpeg().with_file_name("ffprobe"))
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(p)))
    .unwrap()
}

fn wave(p: &Path, channel_variation: usize, n: usize) {
    let bytes = n as u32 * 4;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + bytes).to_le_bytes());
    data.extend(b"WAVEfmt ");
    for x in [16u32] {
        data.extend(x.to_le_bytes());
    }
    for x in [1u16, 2] {
        data.extend(x.to_le_bytes());
    }
    for x in [48000u32, 192000] {
        data.extend(x.to_le_bytes());
    }
    for x in [4u16, 16] {
        data.extend(x.to_le_bytes());
    }
    data.extend(b"data");
    data.extend(bytes.to_le_bytes());
    for i in 0..n {
        for (ch, freq) in [317., 563.].into_iter().enumerate() {
            let t = i as f64 / 48000.;
            let first =
                (std::f64::consts::TAU * (freq + (channel_variation * 109) as f64) * t).sin();
            let second = (std::f64::consts::TAU * (1007. + (ch * 129) as f64) * t).cos();
            let sample = (0.12 * first + 0.04 * second + if i % 16001 == 0 { 0.035 } else { 0. })
                .clamp(-1., 1.);
            data.extend(((sample * 32767.).round() as i16).to_le_bytes());
        }
    }
    fs::write(p, data).unwrap();
}

fn author(t: &MediaTools, mp4: &Path, sound: &Path, fps: u32, tagged: bool) {
    let rate = fps.to_string();
    let tick = format!("1:{fps}");
    let tags = if tagged {
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    } else {
        "setsar=1"
    };
    let mut c = ff(t)
        .args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-video_size",
            "160x96",
            "-framerate",
            &rate,
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(sound)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-vf",
            tags,
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "13",
            "-bf",
            "2",
            "-g",
            &rate,
            "-threads:v",
            "1",
            "-enc_time_base:v",
            &tick,
            "-video_track_timescale",
            "120000",
            "-movie_timescale",
            "48000",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+write_colr+faststart",
        ])
        .arg(mp4)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut w = c.stdin.take().unwrap();
    let mut buf = vec![0u8; SZ];
    for n in 0..2 * (fps as usize) {
        // Y deliberately changes at every ordinal, including 1-apart
        // source frames; high-frequency Cb/Cr catches a changed untouched
        // normalization round-trip and distinct spatial donor behavior.
        for y in 0..H {
            for x in 0..W {
                let j = (x.saturating_sub(48)) / 6;
                let painted = (32..39).contains(&y) || (84..91).contains(&y);
                buf[y * W + x] = if painted && (48..114).contains(&x) {
                    if j == 0 || j < 10 && n & (1 << (j - 1)) != 0 {
                        199
                    } else {
                        42
                    }
                } else {
                    (78 + (x * 3 + y * 5 + n * 13) % 115) as u8
                };
            }
        }
        for y in 0..H / 2 {
            for x in 0..W / 2 {
                buf[Y + y * W / 2 + x] = (38 + (x * 7 + y * 11 + n * 3) % 165) as u8;
                buf[Y + UV + y * W / 2 + x] = (49 + (x * 13 + y * 3 + n * 9) % 150) as u8;
            }
        }
        w.write_all(&buf).unwrap();
    }
    drop(w);
    let r = c.wait_with_output().unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
}

fn timeline(t: &MediaTools, video: &Path, bed: &Path, fps: u32) -> Timeline {
    let mut p = Timeline::default();
    p.base.width = W as u32;
    p.base.height = H as u32;
    p.base.fps = fps;
    for (a, b, gain) in [(1750, 2000, 0.55), (250, 1750, 0.72), (0, 250, 0.63)] {
        p.append_video(t.probe(video).unwrap()).unwrap();
        let v = p.base.clips.last_mut().unwrap();
        v.in_ms = a;
        v.out_ms = b;
        v.volume = gain;
    }
    assert_eq!(p.base.clips[1].id, 2);
    p.set_gap_before(2, 250).unwrap();
    p.audio.push(AudioClip {
        id: 4,
        path: bed.to_path_buf(),
        source_duration_ms: 2500,
        in_ms: 125,
        out_ms: 2375,
        start_ms: 0,
        track: 0,
        gain: 0.6,
    });
    p.validate().unwrap();
    p
}

fn stroke(fps: u32, a: u64, b: u64, feather: f32, strength: f32) -> TemporalStroke {
    TemporalStroke {
        id: 42,
        start_ms: a * 1000 / u64::from(fps),
        end_ms: (b * 1000).div_ceil(u64::from(fps)),
        mode: TemporalMode::HalfSpeedFrames {
            fps,
            start_frame: a,
            end_frame: b,
        },
        points: vec![BrushPoint { x: 0.5, y: 0.375 }],
        radius: RADIUS,
        feather,
        strength,
    }
}

fn settings(p: &Timeline) -> ExportSettings {
    ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(p)
    }
}
fn movie(t: &MediaTools, p: &Timeline, path: &Path) {
    render_with_settings(t, p, path, &settings(p), |_| {})
        .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
}
fn raw(t: &MediaTools, p: &Path, pix: &str) -> Vec<u8> {
    out(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-pix_fmt",
        pix,
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}
fn audio(t: &MediaTools, p: &Path) -> Vec<u8> {
    out(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))
}
fn clocks(t: &MediaTools, p: &Path, fps: u32) -> (Value, Value) {
    let v=probe(t,p,&["-select_streams","v:0","-show_frames","-show_streams","-show_entries","stream=width,height,avg_frame_rate,time_base,duration_ts:frame=best_effort_timestamp,duration"]);
    let s = &v["streams"][0];
    assert_eq!(s["width"], W);
    assert_eq!(s["height"], H);
    assert_eq!(s["time_base"], format!("1/{fps}"));
    let f = v["frames"].as_array().unwrap();
    assert_eq!(f.len(), fps as usize * 9 / 4);
    for (n, x) in f.iter().enumerate() {
        assert_eq!(x["best_effort_timestamp"], n);
        assert_eq!(x["duration"], 1);
    }
    let a=probe(t,p,&["-select_streams","a:0","-show_packets","-show_streams","-show_entries","stream=codec_name,sample_rate,channels,time_base,duration_ts:packet=pts,dts,duration,side_data_list"]);
    let s = &a["streams"][0];
    assert_eq!(s["duration_ts"], PAIRS);
    assert_eq!(s["channels"], 2);
    assert_eq!(s["sample_rate"], "48000");
    assert_eq!(s["time_base"], "1/48000");
    (v, a)
}

fn id(p: &[u8], y: usize) -> Option<usize> {
    assert!(p.len() >= Y);
    if p[y * W + 51] < 140 || p[y * W + 111] > 85 {
        return None;
    }
    Some(
        (1..10)
            .map(|j| usize::from(p[y * W + 51 + 6 * j] > 127) << (j - 1))
            .sum(),
    )
}

fn physical_undisturbed(t: &MediaTools, src: &Path, fps: u32) -> Vec<u8> {
    let src_info=probe(t,src,&["-select_streams","v:0","-show_frames","-show_streams","-show_entries",
        "stream=time_base,start_pts,codec_name,pix_fmt,width,height,avg_frame_rate,field_order,sample_aspect_ratio,color_range,color_space,color_primaries,color_transfer,has_b_frames:frame=best_effort_timestamp,duration,color_range,color_space,color_transfer,color_primaries,interlaced_frame,pict_type"]);
    let v = &src_info["streams"][0];
    assert_eq!(v["time_base"], "1/120000");
    assert_eq!(v["start_pts"], 0);
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["pix_fmt"], "yuv420p");
    assert_eq!(v["sample_aspect_ratio"], "1:1");
    assert_eq!(v["field_order"], "progressive");
    assert_eq!(v["avg_frame_rate"], format!("{fps}/1"));
    assert_eq!(v["color_range"], "tv");
    let frames = src_info["frames"].as_array().unwrap();
    assert_eq!(frames.len(), fps as usize * 2);
    for (i, f) in frames.iter().enumerate() {
        for k in ["color_space", "color_primaries", "color_transfer"] {
            assert_eq!(f[k], "bt709");
        }
        assert_eq!(f["color_range"], "tv");
        assert_eq!(f["interlaced_frame"], 0);
        assert_eq!(f["best_effort_timestamp"], i * 120000 / fps as usize);
        assert_eq!(f["duration"], 120000 / fps as usize);
    }
    assert!(frames.iter().any(|f| f["pict_type"] == "B"));
    let p = raw(t, src, "yuv420p");
    assert_eq!(p.len(), SZ * frames.len());
    for (i, frame) in p.chunks_exact(SZ).enumerate() {
        assert_eq!(id(frame, INNER_BITS), Some(i));
        assert_eq!(id(frame, OUTER_BITS), Some(i));
    }
    p
}

fn expected_map(fps: usize) -> Vec<Option<usize>> {
    (fps * 7 / 4..fps * 2)
        .map(Some)
        .chain(std::iter::repeat_n(None, fps / 4))
        .chain((fps / 4..fps * 7 / 4).map(Some))
        .chain((0..fps / 4).map(Some))
        .collect()
}
fn paint_alpha(x: f64, y: f64, feather: f32, strength: f32) -> u8 {
    let dist = (x - X0).hypot(y - Y0);
    let r = f64::from(RADIUS) * H as f64;
    let inner = r * (1. - f64::from(feather));
    let k = if dist > r {
        0.
    } else if dist <= inner {
        1.
    } else {
        let u = (r - dist) / (r - inner);
        u * u * (3. - 2. * u)
    };
    (k * f64::from(strength) * 255.).round() as u8
}

fn render_oracle(
    dry: &[u8],
    wet: &[u8],
    fps: u32,
    rev: (u64, u64),
    arc: (f32, f32),
    separately_authored_schedule: Option<&[usize]>,
) -> (Vec<usize>, usize, usize) {
    let fps = fps as usize;
    let p = expected_map(fps);
    assert_eq!(dry.len(), SZ * p.len());
    assert_eq!(wet.len(), dry.len());
    let d = dry.chunks_exact(SZ).collect::<Vec<_>>();
    let (a, b) = (rev.0 as usize, rev.1 as usize);
    let mut actual = vec![];
    let mut blended = 0;
    let mut checked_uv = 0;
    for (n, edit) in wet.chunks_exact(SZ).enumerate() {
        let current = d[n];
        let id_ext = id(edit, OUTER_BITS);
        assert_eq!(id_ext, p[n], "exterior original source ID at {fps}/{n}");
        assert_eq!(
            (id(current, INNER_BITS), id(current, OUTER_BITS)),
            (p[n], p[n])
        );
        let Some(recipient) = p[n].filter(|i| n >= fps / 2 && n < fps * 2 && (a..b).contains(i))
        else {
            assert_eq!(edit, current, "full exterior frame Y/Cb/Cr {fps}/{n}");
            continue;
        };
        let donor_id = separately_authored_schedule.map_or_else(
            || a + (recipient - a) / 2,
            |expected| expected[recipient - a],
        );
        let donor_program = fps / 2 + (donor_id - fps / 4);
        let donor = d[donor_program];
        if arc == (0., 1.) {
            assert_eq!(
                id(edit, INNER_BITS),
                Some(donor_id),
                "immutable inner donor at {fps}/{n}"
            );
        }
        assert_eq!(p[donor_program], Some(donor_id));
        if donor_id == recipient {
            assert_eq!(edit, current, "unchanged recipient physical frame");
            continue;
        }
        actual.push(n);
        for y in 0..H {
            for x in 0..W {
                let i = y * W + x;
                let alpha = u32::from(paint_alpha(x as f64, y as f64, arc.0, arc.1));
                let expected =
                    (u32::from(current[i]) * (255 - alpha) + u32::from(donor[i]) * alpha + 127)
                        / 255;
                assert_eq!(
                    u32::from(edit[i]),
                    expected,
                    "Y {fps}/{n}, physical {recipient}->{donor_id}, pixel {x}/{y}, alpha={alpha}"
                );
                if alpha > 0 && alpha < 255 && current[i] != donor[i] {
                    blended += 1;
                }
            }
        }
        for plane in [Y, Y + UV] {
            for y in 0..H / 2 {
                for x in 0..W / 2 {
                    let i = plane + y * W / 2 + x;
                    let dxy = (2. * x as f64 + 0.5 - X0).hypot(2. * y as f64 + 0.5 - Y0);
                    // Use independently measured interiors, far enough from the
                    // chroma resampler's 4:2:0 footprint not to sample either edge.
                    if dxy > f64::from(RADIUS) * H as f64 + 8. {
                        assert_eq!(edit[i], current[i], "exterior chroma {fps}/{n} {x}/{y}");
                        checked_uv += 1;
                    }
                    if arc == (0., 1.) && dxy < f64::from(RADIUS) * H as f64 - 8. {
                        assert_eq!(edit[i], donor[i], "interior chroma {fps}/{n} {x}/{y}");
                        checked_uv += 1;
                    }
                }
            }
        }
    }
    let modified = separately_authored_schedule.map_or(b - a - 1, |expected| {
        assert_eq!(expected.len(), b - a);
        expected
            .iter()
            .enumerate()
            .filter(|&(offset, &id)| a + offset != id)
            .count()
    });
    assert_eq!(actual.len(), modified);
    if arc != (0., 1.) {
        assert!(blended > 50)
    }
    assert!(checked_uv > 0);
    (actual, blended, checked_uv)
}

#[test]
fn actual_half_speed_three_cadences_edges_outside_and_portable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t = MediaTools::discover().unwrap();
    let bed = root.join("independent A1.wav");
    wave(&bed, 1, 120000);
    let wav = root.join("original embedded stereo.wav");
    wave(&wav, 0, 96000);
    for fps in [24, 60, 120] {
        let src = root.join(format!("strict-{fps}.mp4"));
        author(&t, &src, &wav, fps, true);
        physical_undisturbed(&t, &src, fps);
        let base = timeline(&t, &src, &bed, fps);
        let dry = root.join(format!("dry-{fps}.mp4"));
        movie(&t, &base, &dry);
        let base_clock = clocks(&t, &dry, fps);
        let base_pcm = audio(&t, &dry);
        let base_raw = raw(&t, &dry, "yuv420p");
        assert!(base_pcm.len() >= PAIRS * 8 && base_pcm.iter().any(|&n| n != 0));
        let left = u64::from(fps) / 4;
        let right = u64::from(fps) * 7 / 4;
        let windows = [(left, left + 2), (left + 1, left + 8), (right - 6, right)];
        let mut rows = Vec::new();
        for (j, ((a, b), (feather, strength))) in windows.into_iter().zip(ARCS).enumerate() {
            let t_stroke = stroke(fps, a, b, feather, strength);
            let mut p = base.clone();
            p.validate_temporal_half_speed_target(2, &t_stroke).unwrap();
            p.set_temporal_strokes(2, vec![t_stroke]).unwrap();
            let v = compose::verify_temporal_half_speed_clip(&t, &p, 2, &RUN).unwrap();
            v.revalidate().unwrap();
            let tag = root.join(format!("real-edit-{fps}-{j}.kadrs"));
            p.save(&tag).unwrap();
            let q: Value = serde_json::from_slice(&fs::read(&tag).unwrap()).unwrap();
            assert_eq!(q["version"], 44);
            let stable = p.clone();
            let r = Timeline::load(&tag).unwrap();
            assert_eq!(r, p);
            let edited = root.join(format!("half-{fps}-{j}.mp4"));
            movie(&t, &r, &edited);
            assert_eq!(
                audio(&t, &edited),
                base_pcm,
                "actual entire decoded AAC incl tail unchanged"
            );
            assert_eq!(clocks(&t, &edited, fps), base_clock);
            let witness = render_oracle(
                &base_raw,
                &raw(&t, &edited, "yuv420p"),
                fps,
                (a, b),
                (feather, strength),
                None,
            );
            rows.push(((a, b), witness));
            let mut locked = r.clone();
            locked.set_edit_lock(Lane::V1, true).unwrap();
            let locked_snapshot = locked.clone();
            assert!(locked.set_temporal_strokes(2, Vec::new()).is_err());
            assert_eq!(locked, locked_snapshot);
            if fps == 120 && j == 0 {
                let path = root.join("locked-real.mp4");
                movie(&t, &locked, &path);
                assert_eq!(fs::read(path).unwrap(), fs::read(&edited).unwrap());
            }
            let mut malformed = q.clone();
            malformed["version"] = json!(43);
            let bad = root.join("bad-v43.kadrs");
            fs::write(&bad, serde_json::to_vec(&malformed).unwrap()).unwrap();
            assert!(Timeline::load(&bad).is_err());
            let mut malformed = q.clone();
            malformed["timeline"]["temporal_strokes"]["2"][0]["end_ms"] = json!(0);
            fs::write(&bad, serde_json::to_vec(&malformed).unwrap()).unwrap();
            assert!(Timeline::load(&bad).is_err());
            let mut settings = settings(&p);
            settings.fps = if fps == 120 { 60 } else { 120 };
            let refused = root.join(format!("different-export-rate-{fps}-{j}.mp4"));
            assert!(
                render_with_settings(&t, &p, &refused, &settings, |_| {}).is_err()
                    && !refused.exists()
            );
            assert_eq!(p, stable);
            p.set_temporal_strokes(2, Vec::new()).unwrap();
            assert_eq!(p, base);
        }
        let p = root.join(format!("zero-{fps}.mp4"));
        let mut z = base.clone();
        z.set_temporal_strokes(2, vec![stroke(fps, left + 1, left + 8, 0., 0.)])
            .unwrap();
        movie(&t, &z, &p);
        assert_eq!(fs::read(p).unwrap(), fs::read(&dry).unwrap());
        for mode in [
            TemporalMode::Freeze { anchor_ms: 375 },
            TemporalMode::Delay { delay_ms: 129 },
        ] {
            let mut zero = base.clone();
            zero.set_temporal_strokes(
                2,
                vec![TemporalStroke {
                    mode,
                    start_ms: 300,
                    end_ms: 525,
                    strength: 0.,
                    ..stroke(fps, left + 1, left + 8, 0., 1.)
                }],
            )
            .unwrap();
            let inactive = root.join("actual-old-mode-zero.mp4");
            movie(&t, &zero, &inactive);
            assert_eq!(fs::read(&inactive).unwrap(), fs::read(&dry).unwrap());
            fs::remove_file(inactive).unwrap();
        }
        if fps == 120 {
            let tag = root.join("real-edit-120-0.kadrs");
            let stored = Timeline::load(&tag).unwrap();
            let portable = root.join("actual portable half");
            assert_eq!(
                write_portable_copy(&stored, &portable, &RUN)
                    .unwrap()
                    .assets,
                2
            );
            verify_portable_copy(&portable, &RUN).unwrap();
            fs::rename(&src, root.join("source deliberately not present.mp4")).unwrap();
            fs::rename(&bed, root.join("A1 deliberately not present.wav")).unwrap();
            assert!(!src.exists() && !bed.exists());
            let reopen = Timeline::load(&portable.join("Project.kadrs")).unwrap();
            assert_eq!(
                reopen.temporal_strokes_for(2),
                stored.temporal_strokes_for(2)
            );
            let dst = root.join("relocated active 120.mp4");
            movie(&t, &reopen, &dst);
            assert_eq!(
                fs::read(dst).unwrap(),
                fs::read(root.join("half-120-0.mp4")).unwrap()
            );
        }
        println!("{fps}p half-speed physical donor/ROI geometry {rows:?}; {PAIRS} original embedded+independent stereo pairs and AAC unchanged");
    }
}
#[test]
fn strict_source_decline_cancel_stale_identity_without_target_publish() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t = MediaTools::discover().unwrap();
    let snd = root.join("carrier.wav");
    wave(&snd, 0, 96000);
    let bed = root.join("A1.wav");
    wave(&bed, 1, 120000);
    let bad = root.join("untagged.mp4");
    author(&t, &bad, &snd, 60, false);
    let good = root.join("proven-original.mp4");
    author(&t, &good, &snd, 60, true);
    let badrate = root.join("actual-native-24.mp4");
    author(&t, &badrate, &snd, 24, true);
    let s = stroke(60, 16, 23, 0., 1.);
    for refused in [bad, badrate] {
        let mut p = timeline(&t, &refused, &bed, 60);
        p.set_temporal_strokes(2, vec![s.clone()]).unwrap();
        let copy = p.clone();
        assert!(compose::verify_temporal_half_speed_clip(&t, &p, 2, &RUN).is_err());
        let no = root.join("not-created.mp4");
        assert!(render_with_settings(&t, &p, &no, &settings(&p), |_| {}).is_err() && !no.exists());
        assert_eq!(p, copy);
    }
    let mut p = timeline(&t, &good, &bed, 60);
    let base = p.clone();
    for bad in [
        stroke(60, 16, 17, 0., 1.),
        stroke(60, 14, 23, 0., 1.),
        stroke(60, 16, 79, 0., 1.),
    ] {
        assert!(p.set_temporal_strokes(2, vec![bad]).is_err());
        assert_eq!(p, base);
    }
    p.set_temporal_strokes(2, vec![s.clone()]).unwrap();
    let nope = root.join("cancelled.mov");
    let stop = AtomicBool::new(true);
    assert!(compose::verify_temporal_half_speed_clip(&t, &p, 2, &stop).is_err());
    assert!(!nope.exists());
    let w = compose::verify_temporal_half_speed_clip(&t, &p, 2, &RUN).unwrap();
    w.revalidate().unwrap();
    // Replace only an inert top-level free atom after a real witness. The
    // actual encoded essence/clock is still decodable but file identity is new.
    let before = raw(&t, &good, "yuv420p");
    let before_a = audio(&t, &good);
    let mut x = fs::read(&good).unwrap();
    x.extend(16_u32.to_be_bytes());
    x.extend(b"freeQA60DRAW");
    let replacement = root.join("other_inode.mp4");
    fs::write(&replacement, x).unwrap();
    fs::rename(replacement, &good).unwrap();
    assert!(w.revalidate().is_err());
    assert_eq!(raw(&t, &good, "yuv420p"), before);
    assert_eq!(audio(&t, &good), before_a);
    // Now let a genuine render run its real proof, but replace the media
    // once after preparation progress has started. A failing render must
    // never publish the outgoing movie or leave a staged movie visible.
    let once = AtomicBool::new(false);
    let pending = root.join("stale-not-published.mp4");
    let prev = fs::read(&good).unwrap();
    let again = root.join("replace-during-render.mp4");
    let mut x = prev.clone();
    *x.last_mut().unwrap() ^= 1;
    fs::write(&again, x).unwrap();
    let repr = render_with_settings(&t, &p, &pending, &settings(&p), |_| {
        if !once.swap(true, Ordering::SeqCst) {
            fs::rename(&again, &good).unwrap();
        }
    });
    assert!(once.load(Ordering::SeqCst));
    assert!(repr.is_err() && !pending.exists(), "{repr:?}");
    assert!(fs::read_dir(root).unwrap().all(|p| !p
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".kadrs")));
    let before = p.clone();
    let mut invalid = s.clone();
    invalid.end_ms -= 1;
    assert!(p.set_temporal_strokes(2, vec![invalid]).is_err());
    assert_eq!(p, before);
    p.set_temporal_strokes(2, Vec::new()).unwrap();
    assert_eq!(p, base);
}

fn doubled_stroke(fps: u32, first: u64, end: u64, feather: f32) -> TemporalStroke {
    TemporalStroke {
        mode: TemporalMode::DoubleSpeedFrames {
            fps,
            start_frame: first,
            end_frame: end,
        },
        ..stroke(fps, first, end, feather, 1.0)
    }
}

#[test]
fn exact_double_speed_manual_physical_schedule_native_codec_and_portable() {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path();
    let t = MediaTools::discover().unwrap();
    let with_sound = r.join("source soundtrack stereo.wav");
    let bed = r.join("independent A1.wav");
    wave(&with_sound, 0, 96000);
    wave(&bed, 1, 120000);
    // These ordinals are independently authored literals, not the Rust
    // donor function. 120 starts five frames before the exact trim OUT=210.
    let cases: [(u32, u64, u64, &[usize], f32); 3] = [
        (24, 6, 9, &[6, 8, 8], 0.0),
        (60, 59, 65, &[59, 61, 63, 64, 64, 64], 0.50),
        (120, 205, 210, &[205, 207, 209, 209, 209], 0.0),
    ];
    for (fps, start, end, donors, feather) in cases {
        let src = r.join(format!("physical 2x {fps}.mp4"));
        author(&t, &src, &with_sound, fps, true);
        let _ = physical_undisturbed(&t, &src, fps);
        let b = timeline(&t, &src, &bed, fps);
        let (before, after) = (
            r.join(format!("dry2x {fps}.mp4")),
            r.join(format!("wet2x {fps}.mp4")),
        );
        movie(&t, &b, &before);
        let mut dormant = b.clone();
        let mut disabled = doubled_stroke(fps, start, end, 0.0);
        disabled.strength = 0.0;
        dormant.set_temporal_strokes(2, vec![disabled]).unwrap();
        compose::verify_temporal_double_speed_clip(&t, &dormant, 2, &RUN)
            .unwrap()
            .revalidate()
            .unwrap();
        let zero = r.join(format!("zero2x {fps}.mp4"));
        movie(&t, &dormant, &zero);
        assert_eq!(fs::read(&zero).unwrap(), fs::read(&before).unwrap());
        let mut p = b.clone();
        assert!(p
            .set_temporal_strokes(2, vec![doubled_stroke(fps, start, start + 2, 0.0)])
            .is_err());
        assert_eq!(p, b);
        p.set_temporal_strokes(2, vec![doubled_stroke(fps, start, end, feather)])
            .unwrap();
        let proof = compose::verify_temporal_double_speed_clip(&t, &p, 2, &RUN).unwrap();
        proof.revalidate().unwrap();
        let saved = r.join(format!("double {fps}.kadrs"));
        p.save(&saved).unwrap();
        let q: Value = serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
        assert_eq!(q["version"], 45);
        let open = Timeline::load(&saved).unwrap();
        assert_eq!(open, p);
        let mut s = settings(&p);
        s.fps = if fps == 120 { 60 } else { 120 };
        assert!(render_with_settings(&t, &open, &after, &s, |_| {}).is_err() && !after.exists());
        movie(&t, &open, &after);
        let (changed, blended, uv) = render_oracle(
            &raw(&t, &before, "yuv420p"),
            &raw(&t, &after, "yuv420p"),
            fps,
            (start, end),
            (feather, 1.0),
            Some(donors),
        );
        let pcm = audio(&t, &before);
        assert!(pcm.len() >= PAIRS * 8);
        assert_eq!(audio(&t, &after), pcm);
        assert_eq!(clocks(&t, &before, fps), clocks(&t, &after, fps));
        let aac = |path: &Path| {
            out(ff(&t)
                .args(["-i"])
                .arg(path)
                .args(["-map", "0:a:0", "-c", "copy", "-f", "adts", "pipe:1"]))
        };
        assert_eq!(aac(&before), aac(&after));
        let mut malformed = q;
        malformed["version"] = 44.into();
        let invalid = r.join("invalid older version.kadrs");
        fs::write(&invalid, serde_json::to_vec(&malformed).unwrap()).unwrap();
        assert!(Timeline::load(&invalid).is_err());
        if fps == 120 {
            let pack = r.join("2x exact portable");
            assert_eq!(write_portable_copy(&open, &pack, &RUN).unwrap().assets, 2);
            verify_portable_copy(&pack, &RUN).unwrap();
            fs::remove_file(&src).unwrap();
            fs::remove_file(&bed).unwrap();
            let reread = Timeline::load(&pack.join("Project.kadrs")).unwrap();
            let portable = r.join("portable 2x.mp4");
            movie(&t, &reread, &portable);
            assert_eq!(fs::read(portable).unwrap(), fs::read(after).unwrap());
        }
        println!("REAL {fps}p physical {start}..{end} -> {donors:?}, changed program {changed:?}, feather {blended} samples, {uv} chroma comparisons; PTS/AAC/PCM exact");
    }
}

#[test]
fn double_speed_witness_detects_same_essence_replacement_and_declines_out_of_trim() {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path();
    let t = MediaTools::discover().unwrap();
    let src = r.join("strict60.mp4");
    let carrier = r.join("carrier.wav");
    let bed = r.join("A1.wav");
    wave(&carrier, 0, 96000);
    wave(&bed, 1, 120000);
    author(&t, &src, &carrier, 60, true);
    let mut timeline = timeline(&t, &src, &bed, 60);
    let before = timeline.clone();
    assert!(timeline
        .set_temporal_strokes(2, vec![doubled_stroke(60, 102, 106, 0.0)])
        .is_err());
    assert_eq!(timeline, before);
    timeline
        .set_temporal_strokes(2, vec![doubled_stroke(60, 101, 105, 0.0)])
        .unwrap();
    let witness = compose::verify_temporal_double_speed_clip(&t, &timeline, 2, &RUN).unwrap();
    let essence = raw(&t, &src, "yuv420p");
    let replacement = r.join("replaced.mp4");
    let mut bytes = fs::read(&src).unwrap();
    bytes.extend(16_u32.to_be_bytes());
    bytes.extend(b"freeQA2xtest");
    fs::write(&replacement, &bytes).unwrap();
    fs::rename(&replacement, &src).unwrap();
    assert!(witness.revalidate().is_err());
    assert_eq!(raw(&t, &src, "yuv420p"), essence);
    let next = r.join("replace during render.mp4");
    let e = bytes.last_mut().unwrap();
    *e ^= 1;
    fs::write(&next, bytes).unwrap();
    let active = AtomicBool::new(false);
    let pending = r.join("must not publish.mp4");
    let result = render_with_settings(&t, &timeline, &pending, &settings(&timeline), |_| {
        if !active.swap(true, Ordering::SeqCst) {
            fs::rename(&next, &src).unwrap();
        }
    });
    assert!(
        active.load(Ordering::SeqCst) && result.is_err() && !pending.exists(),
        "{result:?}"
    );
    assert!(r.read_dir().unwrap().all(|p| !p
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".kadrs")));
}
