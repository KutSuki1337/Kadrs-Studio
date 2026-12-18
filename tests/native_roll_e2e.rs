//! Independent FFmpeg acceptance of a one-frame native Roll. Expected trim,
//! program and PCM coordinates are hand-authored, not read from the plan.
use kadrs::compose::render_with_settings;
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::media::MediaTools;
use kadrs::precision_edit::{plan, plan_native, Operation};
use kadrs::timeline::{AudioClip, Timeline};
use kadrs::track_locks::Lane;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SR: usize = 48_000;
const SOURCE_MS: [(usize, usize); 3] = [(250, 1000), (1000, 1750), (500, 1000)];
const GUIDE_TRIM: usize = 127;
const CUES: [usize; 4] = [202, 726, 1237, 1771];
const GAIN: f32 = 0.53;
type Pair = [f32; 2];
type Ranges = [(usize, usize); 3];

fn run(c: &mut Command) -> Vec<u8> {
    let out = c.output().expect("local FFmpeg/FFprobe");
    assert!(
        out.status.success(),
        "{c:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}
fn wav(path: &Path, n: usize, f: impl Fn(usize) -> Pair) -> Vec<Pair> {
    let len = (n * 4) as u32;
    let mut b = Vec::new();
    b.extend(b"RIFF");
    b.extend((len + 36).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16_u32.to_le_bytes());
    b.extend(1_u16.to_le_bytes());
    b.extend(2_u16.to_le_bytes());
    b.extend(48_000_u32.to_le_bytes());
    b.extend(192_000_u32.to_le_bytes());
    b.extend(4_u16.to_le_bytes());
    b.extend(16_u16.to_le_bytes());
    b.extend(b"data");
    b.extend(len.to_le_bytes());
    let saved = (0..n)
        .map(|p| {
            f(p).map(|v| {
                assert!(v.is_finite() && v.abs() < 0.42);
                let x = (v * 32767.).round() as i16;
                b.extend(x.to_le_bytes());
                f32::from(x) / 32768.
            })
        })
        .collect();
    fs::write(path, b).unwrap();
    saved
}
fn generated(tools: &MediaTools, fps: usize, i: usize, movie: &Path, audio: &Path) {
    use std::f64::consts::TAU;
    wav(audio, 120_000, |p| {
        let t = p as f64 / SR as f64;
        let d = i as f64;
        let s = |x: f64| (TAU * x).sin();
        [
            (0.157 * s((243. + 323. * d) * t + (83. + 19. * d) * t * t)
                + 0.036 * s(1203. * t + 0.01 * s(14.1 * t))) as f32,
            (0.166 * s((381. + 211. * d) * t + (67. + 23. * d) * t * t)
                + 0.041 * s(1449. * t + 0.02 * s(23.9 * t))) as f32,
        ]
    });
    let tag = i * 512;
    let pattern=format!("nullsrc=s=160x90:r={fps}:d=2.5,geq=lum='if(between(Y,20,45),26+201*mod(floor(({tag}+N)/pow(2,floor(X/12))),2),48+92*lt(abs(X-mod(N*9+{tag},W)),10))':cb={}:cr={}",94+i*21,143+i*14);
    run(Command::new(tools.ffmpeg())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            &pattern,
            "-i",
        ])
        .arg(audio)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-vf",
            "setsar=1",
            "-pix_fmt",
            "yuv420p",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-c:a",
            "aac",
            "-b:a",
            "320k",
            "-video_track_timescale",
            "120000",
        ])
        .arg(movie));
}
fn raw(tools: &MediaTools, p: &Path, args: &[&str]) -> Vec<u8> {
    run(Command::new(tools.ffmpeg())
        .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
        .arg(p)
        .args(["-filter_threads", "1"])
        .args(args)
        .arg("pipe:1"))
}
fn picture(tools: &MediaTools, p: &Path) -> Vec<usize> {
    let b = raw(
        tools,
        p,
        &[
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            "crop=160:4:0:28,scale=80:1:flags=area,format=gray",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
        ],
    );
    assert_eq!(b.len() % 80, 0);
    b.chunks_exact(80)
        .map(|r| {
            (0..12).fold(0, |acc, i| {
                let y = r[i * 6 + 3];
                assert!(!(75..=175).contains(&y), "ambiguous luma barcode {y}");
                acc | (usize::from(y > 127) << i)
            })
        })
        .collect()
}
fn sound(tools: &MediaTools, p: &Path) -> Vec<Pair> {
    let b = raw(
        tools,
        p,
        &["-map", "0:a:0", "-ar", "48000", "-ac", "2", "-f", "f32le"],
    );
    assert_eq!(b.len() % 8, 0);
    b.chunks_exact(8)
        .map(|x| {
            [
                f32::from_le_bytes(x[..4].try_into().unwrap()),
                f32::from_le_bytes(x[4..].try_into().unwrap()),
            ]
        })
        .collect()
}
fn probe(tools: &MediaTools, p: &Path, args: &[&str]) -> Value {
    let ffprobe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    serde_json::from_slice(&run(Command::new(ffprobe)
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(p)))
    .unwrap()
}
fn n(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str()?.parse().ok()).unwrap()
}
fn rational(v: &Value) -> (i64, i64) {
    let (a, b) = v.as_str().unwrap().split_once('/').unwrap();
    (a.parse().unwrap(), b.parse().unwrap())
}
fn clocks(tools: &MediaTools, p: &Path, fps: usize, total: usize) {
    let v=probe(tools,p,&["-select_streams","v:0","-show_streams","-show_frames","-show_entries","stream=codec_name,time_base,start_pts,duration_ts,avg_frame_rate:frame=best_effort_timestamp"]);
    let s = &v["streams"][0];
    let (a, b) = rational(&s["time_base"]);
    assert_eq!(s["codec_name"], "h264");
    assert_eq!(rational(&s["avg_frame_rate"]), (fps as i64, 1));
    assert_eq!(n(&s["start_pts"]), 0);
    assert_eq!(n(&s["duration_ts"]) * a * fps as i64, total as i64 * b);
    let list = v["frames"].as_array().unwrap();
    assert_eq!(list.len(), total);
    for (i, p) in list.iter().enumerate() {
        assert_eq!(
            n(&p["best_effort_timestamp"]) * a * fps as i64,
            i as i64 * b
        );
    }
    let a=probe(tools,p,&["-select_streams","a:0","-show_streams","-show_packets","-show_entries","stream=codec_name,time_base,channels,sample_rate,start_pts,duration_ts:packet=pts,duration,side_data_list"]);
    let s = &a["streams"][0];
    let count = (total * SR / fps) as i64;
    assert_eq!(s["codec_name"], "aac");
    assert_eq!(rational(&s["time_base"]), (1, SR as i64));
    assert_eq!(
        (
            n(&s["channels"]),
            n(&s["sample_rate"]),
            n(&s["start_pts"]),
            n(&s["duration_ts"])
        ),
        (2, SR as i64, 0, count)
    );
    let packets = a["packets"].as_array().unwrap();
    assert_eq!(n(&packets[0]["pts"]), -1024);
    assert!(packets[0]["side_data_list"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["skip_samples"] == 1024));
    let mut end = 0;
    for packet in &packets[1..] {
        assert_eq!(n(&packet["pts"]), end);
        let duration = n(&packet["duration"]);
        assert!((1..=1024).contains(&duration));
        end += duration;
    }
    assert_eq!(end, count);
}
fn corr(a: &[Pair], b: &[Pair]) -> f64 {
    let (x, y, xy) = a.iter().zip(b).flat_map(|(p, q)| p.iter().zip(q)).fold(
        (0., 0., 0.),
        |(x, y, xy), (&p, &q)| {
            let (p, q) = (p as f64, q as f64);
            (x + p * p, y + q * q, xy + p * q)
        },
    );
    assert!(x > 0.02 && y > 0.02);
    xy / (x * y).sqrt()
}
fn lag(a: &[Pair], b: &[Pair], l: usize, r: usize) -> (f64, isize) {
    (-6_isize..=6)
        .map(|d| {
            (
                corr(
                    &a[l.checked_add_signed(d).unwrap()..r.checked_add_signed(d).unwrap()],
                    &b[l..r],
                ),
                d,
            )
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .unwrap()
}
fn mix(p: Pair, q: Pair) -> Pair {
    [p[0] + q[0], p[1] + q[1]]
}
fn mse(p: Pair, q: Pair) -> f64 {
    (0..2).map(|i| f64::from(p[i] - q[i]).powi(2)).sum()
}
fn av(
    tools: &MediaTools,
    p: &Path,
    fps: usize,
    spans: Ranges,
    donors: &[Vec<Pair>; 3],
    guide: &[Pair],
) -> Vec<usize> {
    let spf = SR / fps;
    let first = spans[0].1 - spans[0].0;
    let second = first + spans[1].1 - spans[1].0;
    assert_eq!(second, 3 * fps / 2);
    let total = 2 * fps;
    let count = total * spf;
    clocks(tools, p, fps, total);
    let pic = picture(tools, p);
    let desired: Vec<_> = spans
        .into_iter()
        .enumerate()
        .flat_map(|(i, (l, r))| (l..r).map(move |v| 512 * i + v))
        .collect();
    assert_eq!(pic, desired, "decoded original donor order for {p:?}");
    let out = sound(tools, p);
    assert!((count..count + 1024).contains(&out.len()));
    assert!(out.iter().flatten().all(|v| v.is_finite() && v.abs() < 0.5));
    let unmixed: Vec<_> = spans
        .into_iter()
        .enumerate()
        .flat_map(|(i, (l, r))| donors[i][l * spf..r * spf].iter().copied())
        .collect();
    let expected: Vec<_> = unmixed
        .iter()
        .zip(guide)
        .map(|(&a, &b)| mix(a, b))
        .collect();
    let seams = [first * spf, second * spf];
    for w in [0, seams[0], seams[1], count].windows(2) {
        let (c, d) = lag(&out, &expected, w[0] + 900, w[1] - 900);
        assert!(c >= 0.99 && d.abs() <= 2, "{p:?}: audio corr/lag {c} {d}");
    }
    let mut errors = Vec::new();
    for (i, &cut) in seams.iter().enumerate() {
        let left = spans[i].1 * spf;
        let right = spans[i + 1].0 * spf;
        let costs: Vec<_> = (-120_isize..120)
            .map(|d| {
                let at = cut.checked_add_signed(d).unwrap();
                (
                    mse(
                        out[at],
                        mix(donors[i][left.checked_add_signed(d).unwrap()], guide[at]),
                    ),
                    mse(
                        out[at],
                        mix(
                            donors[i + 1][right.checked_add_signed(d).unwrap()],
                            guide[at],
                        ),
                    ),
                )
            })
            .collect();
        let mut cost: f64 = costs.iter().map(|p| p.1).sum();
        let mut best = (cost, -120);
        for (i, (l, r)) in costs.into_iter().enumerate() {
            cost += l - r;
            if cost < best.0 {
                best = (cost, i as isize + 1 - 120);
            }
        }
        assert!(
            best.1.abs() <= 48,
            "{p:?}: PCM join {cut} displaced by {} samples",
            best.1
        );
        errors.push(best.1);
    }
    // Subtract independently decoded originals. Verify actual non-silent A
    // events against their own programme clock, including one over the join.
    let a: Vec<_> = out
        .iter()
        .zip(&unmixed)
        .map(|(x, y)| [x[0] - y[0], x[1] - y[1]])
        .collect();
    let guides = CUES.map(|t| {
        let l = t * 48 + 200;
        let (q, d) = lag(&a, guide, l, l + 2300);
        assert!(q >= 0.95 && d.abs() <= 2, "{p:?}: A cue at {t} ms {q} {d}");
        d
    });
    eprintln!("{} @ {fps}: {total} source IDs + rational PTS, cuts {first}/{second}, {count} samples ({spf}/frame), AAC residuals {errors:?}, A cue lags {guides:?}",p.file_name().unwrap().to_string_lossy());
    pic
}
fn render(tools: &MediaTools, t: &Timeline, p: &Path) {
    let mut settings = ExportSettings::from_timeline(t);
    settings.video_rate = VideoRate::Crf(0);
    settings.audio_kbps = 320;
    render_with_settings(tools, t, p, &settings, |_| {}).unwrap();
}
#[test]
fn signed_native_roll_ffmpeg_at_24_60_120_preserves_clock_outer_frames_and_independent_a() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe required for acceptance");
    for fps in [24usize, 60, 120] {
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path();
        let mut t = Timeline::default();
        t.base.width = 160;
        t.base.height = 90;
        t.base.fps = fps as u32;
        let names: [PathBuf; 3] = std::array::from_fn(|i| p.join(format!("Donor {i}.mp4")));
        for (i, file) in names.iter().enumerate() {
            generated(&tools, fps, i, file, &p.join(format!("Donor {i}.wav")));
            let count = 5 * fps / 2;
            assert_eq!(
                picture(&tools, file),
                (0..count).map(|n| i * 512 + n).collect::<Vec<_>>()
            );
            clocks(&tools, file, fps, count);
            t.append_video(tools.probe(file).unwrap()).unwrap();
            t.trim_video(i, SOURCE_MS[i].0 as u64, SOURCE_MS[i].1 as u64)
                .unwrap();
        }
        let before = names.each_ref().map(|p| fs::read(p).unwrap());
        let donors = names.each_ref().map(|p| sound(&tools, p));
        let path = p.join("Unrelated original A1.wav");
        let g = wav(&path, 120_000, |n| {
            let val = CUES
                .into_iter()
                .enumerate()
                .map(|(i, t)| {
                    let Some(d) = n.checked_sub((t + GUIDE_TRIM) * 48).filter(|d| *d < 3500) else {
                        return 0.;
                    };
                    let t = d as f64 / SR as f64;
                    let envelope = (std::f64::consts::PI * d as f64 / 3500.).sin().powi(2);
                    0.24 * envelope
                        * (std::f64::consts::TAU * ((3200. + 303. * i as f64) * t + 3920. * t * t))
                            .sin()
                })
                .sum::<f64>() as f32;
            [val, -0.79 * val]
        });
        let guide: Vec<_> = g[GUIDE_TRIM * 48..]
            .iter()
            .map(|s| s.map(|x| x * GAIN))
            .collect();
        let guide_bytes = fs::read(&path).unwrap();
        t.audio.push(AudioClip {
            id: 4,
            path: path.clone(),
            source_duration_ms: 2500,
            in_ms: GUIDE_TRIM as u64,
            out_ms: (GUIDE_TRIM + 2000) as u64,
            start_ms: 0,
            gain: GAIN,
            track: 0,
        });
        t.validate().unwrap();
        let orig = t.clone();
        let legacy = p.join("Original.kadrs");
        t.save(&legacy).unwrap();
        let legacy_bytes = fs::read(&legacy).unwrap();
        let v: Value = serde_json::from_slice(&legacy_bytes).unwrap();
        assert!(n(&v["version"]) < 18);
        assert!(plan_native(&t, 1, Operation::Roll, 0, false)
            .unwrap()
            .is_none());
        assert!(
            plan(&t, 1, Operation::Roll, 3, false).is_err(),
            "compatible mode refuses Roll"
        );
        assert!(
            plan_native(&t, 3, Operation::Roll, 1, false).is_err(),
            "no right neighbor"
        );
        let base = SOURCE_MS.map(|(l, r)| (l * fps / 1000, r * fps / 1000));
        let baseline = p.join("native Roll baseline.mp4");
        render(&tools, &t, &baseline);
        let baseline_ids = av(&tools, &baseline, fps, base, &donors, &guide);
        for d in [-1_isize, 1] {
            let mut independent = base;
            independent[0].1 = base[0].1.checked_add_signed(d).unwrap();
            independent[1].0 = base[1].0.checked_add_signed(d).unwrap();
            let cut = plan_native(&t, 1, Operation::Roll, d as i64, false)
                .unwrap()
                .unwrap();
            assert_eq!(cut.proof_ids, [1, 2, 3]);
            assert_eq!(cut.changes.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2]);
            assert_eq!(cut.timeline.audio, t.audio);
            let doc = p.join(format!("Roll {d:+}.kadrs"));
            cut.timeline.save(&doc).unwrap();
            let v: Value = serde_json::from_slice(&fs::read(&doc).unwrap()).unwrap();
            assert_eq!(v["version"], 18);
            let rows = &v["timeline"]["native_v1"];
            assert_eq!(rows["fps"], fps);
            assert_eq!(rows["clips"].as_array().unwrap().len(), 3);
            for (i, (a, b)) in independent.into_iter().enumerate() {
                let row = &rows["clips"][i];
                assert_eq!(
                    (n(&row["id"]), n(&row["source_in"]), n(&row["source_out"])),
                    (i as i64 + 1, a as i64, b as i64)
                );
            }
            let opened = Timeline::load(&doc).unwrap();
            assert_eq!(opened, cut.timeline);
            let movie = p.join(format!("native Roll {d:+}.mp4"));
            render(&tools, &opened, &movie);
            let ids = av(&tools, &movie, fps, independent, &donors, &guide);
            let changes: Vec<_> = baseline_ids
                .iter()
                .copied()
                .zip(ids)
                .enumerate()
                .filter_map(|(i, (a, b))| (a != b).then_some(i))
                .collect();
            assert_eq!(changes, [if d > 0 { 3 * fps / 4 } else { 3 * fps / 4 - 1 }]);
            let undone = plan_native(&opened, 1, Operation::Roll, (-d) as i64, false)
                .unwrap()
                .unwrap();
            assert_eq!(undone.proof_ids, [1, 2]);
            for (r, (a, b)) in undone
                .timeline
                .native_v1
                .unwrap()
                .clips
                .into_iter()
                .zip(base)
            {
                assert_eq!((r.source_in, r.source_out), (a as u64, b as u64));
            }
        }
        // Persisted editorial intent, not amplitude/gain or render state.
        let mut locks = t.clone();
        locks.set_edit_lock(Lane::V1, true).unwrap();
        assert!(plan_native(&locks, 1, Operation::Roll, 1, false).is_err());
        assert!(plan_native(&locks, 1, Operation::Roll, 0, false)
            .unwrap()
            .is_none());
        locks.set_edit_lock(Lane::V1, false).unwrap();
        locks.set_edit_lock(Lane::Audio(0), true).unwrap();
        assert!(
            plan_native(&locks, 1, Operation::Roll, 1, false)
                .unwrap()
                .is_some(),
            "A edit-only lock does not block a V1 edit"
        );
        locks.set_sync_lock(0, true).unwrap();
        let crossing = locks.clone();
        assert!(
            plan_native(&locks, 1, Operation::Roll, 1, false).is_err(),
            "A1 overlaps the changed program interval"
        );
        assert_eq!(locks, crossing);
        locks.audio[0].start_ms = 1200;
        locks.audio[0].out_ms = (GUIDE_TRIM + 500) as u64;
        locks.validate().unwrap();
        let doc = p.join("Protected but outside Roll.kadrs");
        locks.save(&doc).unwrap();
        let js: Value = serde_json::from_slice(&fs::read(&doc).unwrap()).unwrap();
        assert_eq!(js["version"], 19);
        let opened = Timeline::load(&doc).unwrap();
        assert_eq!(opened, locks);
        let allowed = plan_native(&opened, 1, Operation::Roll, -1, false)
            .unwrap()
            .unwrap();
        assert_eq!(allowed.timeline.audio, opened.audio);
        assert_eq!(t, orig);
        assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
        assert_eq!(names.each_ref().map(|p| fs::read(p).unwrap()), before);
        assert_eq!(fs::read(&path).unwrap(), guide_bytes);
    }
}
