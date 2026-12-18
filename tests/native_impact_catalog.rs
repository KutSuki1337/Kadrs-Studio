//! Independent Linux differential oracle for the six authored Impact recipes.
//! All RGB witness geometry and both stereo carriers are generated locally.
//! The real exporter is interrogated via raw YUV, real AAC and ffprobe clocks.
//! A separate thin FFmpeg recorder taps the same production graph before AAC.
#![cfg(target_os = "linux")]
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::{ImpactPreset, ImpactPulse},
    impact_catalog::CATALOG,
    impact_catalog_draft::CatalogDraft,
    impact_preview::render_impact_catalog_ab,
    impact_v2::{
        read_impact_preset_fx, write_impact_preset_fx_new, ImpactChroma, ImpactChromaDirection,
        ImpactPresetFx,
    },
    media::MediaTools,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const W: usize = 160;
const H: usize = 96;
const N: usize = W * H;
const UV: usize = N / 4;
const STRIDE: usize = N + 2 * UV;
const SAMPLES: usize = 120_000;
const PROGRAM_IN: usize = 12_000; // nonzero 250ms source-video trim
const AUDIO_IN: usize = 6_000; // distinct nonzero 125ms source-audio trim
static RUN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Recipe {
    id: &'static str,
    a: i64,
    h: i64,
    d: i64,
    intensity: f32,
    flash: f32,
    duck: f32,
    chroma: i32,
    offset: i32,
}

const RECIPES: [Recipe; 6] = [
    Recipe {
        id: "soft-glint",
        a: 720,
        h: 480,
        d: 4800,
        intensity: 0.75,
        flash: 0.5,
        duck: 0.,
        chroma: 0,
        offset: 0,
    },
    Recipe {
        id: "sound-pocket",
        a: 2400,
        h: 1920,
        d: 8640,
        intensity: 0.75,
        flash: 0.,
        duck: 0.625,
        chroma: 0,
        offset: 0,
    },
    Recipe {
        id: "color-drift",
        a: 1440,
        h: 1920,
        d: 6240,
        intensity: 0.75,
        flash: 0.,
        duck: 0.,
        chroma: -6,
        offset: 0,
    },
    Recipe {
        id: "cut-tap",
        a: 0,
        h: 240,
        d: 2880,
        intensity: 0.875,
        flash: 0.625,
        duck: 0.25,
        chroma: 0,
        offset: 0,
    },
    Recipe {
        id: "edge-beat",
        a: 960,
        h: 960,
        d: 7200,
        intensity: 0.625,
        flash: 0.375,
        duck: 0.,
        chroma: 8,
        offset: 0,
    },
    Recipe {
        id: "color-echo",
        a: 720,
        h: 480,
        d: 3600,
        intensity: 0.75,
        flash: 0.3125,
        duck: 0.375,
        chroma: 8,
        offset: 6000,
    },
];
// First five sit far apart; Echo's edited manual peak/shape also uses a non-grid sample.
const PEAKS: [i64; 6] = [12000, 30000, 48000, 66000, 84000, 102000];
const ECHO_EDIT: Recipe = Recipe {
    intensity: 0.625,
    flash: 0.375,
    duck: 0.5,
    chroma: -7,
    offset: 7_111,
    ..RECIPES[5]
};
const EDIT_PEAK: i64 = 101_917;
impl Recipe {
    fn preset(self) -> ImpactPresetFx {
        ImpactPresetFx {
            shape: ImpactPreset {
                attack_samples: self.a as u32,
                hold_samples: self.h as u32,
                decay_samples: self.d as u32,
                intensity: self.intensity,
                flash: self.flash,
                duck: self.duck,
            },
            chroma: (self.chroma != 0).then_some(ImpactChroma {
                amount: self.chroma.unsigned_abs() as u8,
                direction: if self.chroma < 0 {
                    ImpactChromaDirection::Left
                } else {
                    ImpactChromaDirection::Right
                },
                offset_samples: self.offset,
            }),
        }
    }
    fn weight(self, sample: i64, peak: i64) -> f64 {
        let t = sample - peak;
        let take = if t < 0 {
            if self.a == 0 {
                0.
            } else {
                (self.a + t) as f64 / self.a as f64
            }
        } else if t <= self.h {
            1.
        } else {
            (self.h + self.d - t) as f64 / self.d as f64
        };
        take.clamp(0., 1.) * f64::from(self.intensity)
    }
}

fn output(c: &mut Command) -> Vec<u8> {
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
    let fp = t.ffmpeg().with_file_name("ffprobe");
    serde_json::from_slice(&output(
        Command::new(fp)
            .args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(p),
    ))
    .unwrap()
}

fn audio_sample(ch: usize, i: usize) -> i16 {
    let phase = |frequency: f64| std::f64::consts::TAU * frequency * (i as f64) / 48_000.;
    let signal = if ch == 0 {
        0.19 * phase(367.).sin() + 0.052 * phase(1139.).cos()
    } else {
        0.151 * phase(613.).sin() + 0.047 * phase(1511.).cos()
    };
    (signal * 32767.).round() as i16
}

fn wav(p: &Path) {
    let size = 144000u32 * 4;
    let mut b = b"RIFF".to_vec();
    b.extend((size + 36).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(48000u32.to_le_bytes());
    b.extend(192000u32.to_le_bytes());
    b.extend(4u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend(size.to_le_bytes());
    for i in 0..144000 {
        for ch in 0..2 {
            b.extend(audio_sample(ch, i).to_le_bytes());
        }
    }
    fs::write(p, b).unwrap();
}

fn video(t: &MediaTools, p: &Path, fps: u32) {
    let mut child=ff(t)
        .args(["-f","rawvideo","-pix_fmt","yuv420p","-video_size","160x96","-framerate",&fps.to_string(),"-i","pipe:0","-an",
            "-vf","setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v","libx264","-preset","ultrafast","-crf","0","-bf","0","-threads:v","1",
            "-video_track_timescale","120000"]).arg(p)
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let mut pix = vec![0; STRIDE];
    for n in 0..(3 * fps as usize) {
        for y in 0..H {
            for x in 0..W {
                let bits = n + 17;
                pix[y * W + x] = if (10..22).contains(&y) && (16..144).contains(&x) {
                    let b = (x - 16) / 12;
                    if b == 0 || (b <= 9 && bits & (1 << (b - 1)) != 0) {
                        179
                    } else {
                        44
                    }
                } else {
                    (72 + (y * 5 + x * 3) / 16 + (n % 7)) as u8
                };
            }
        }
        for y in 0..H / 2 {
            for x in 0..W / 2 {
                pix[N + y * W / 2 + x] = (49 + (x * 11 + y * 7 + n * 3) % 156) as u8;
                pix[N + UV + y * W / 2 + x] = (56 + (x * 13 + y * 17 + n * 5) % 148) as u8;
            }
        }
        pipe.write_all(&pix).unwrap();
    }
    drop(pipe);
    let r = child.wait_with_output().unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
}
fn make(t: &MediaTools, v: &Path, a: &Path, fps: u32) -> Timeline {
    let mut p = Timeline::default();
    p.base.width = W as u32;
    p.base.height = H as u32;
    p.base.fps = fps;
    p.append_video(t.probe(v).unwrap()).unwrap();
    p.base.clips[0].in_ms = 250;
    p.base.clips[0].out_ms = 2750;
    p.audio.push(AudioClip {
        id: 2,
        path: a.into(),
        source_duration_ms: 3000,
        in_ms: 125,
        out_ms: 2625,
        start_ms: 0,
        gain: 1.,
        track: 0,
    });
    p.validate().unwrap();
    p
}

fn render(t: &MediaTools, p: &Timeline, file: &Path) {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(p)
    };
    render_with_settings(t, p, file, &settings, |_| {})
        .unwrap_or_else(|e| panic!("{}: {e:#}", file.display()));
}

fn physical_video(t: &MediaTools, p: &Path) -> Vec<u8> {
    output(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}
fn clock(t: &MediaTools, p: &Path, fps: u32) -> (Value, Value) {
    let v = probe(
        t,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "stream=width,height,avg_frame_rate,time_base,duration_ts:frame=best_effort_timestamp",
        ],
    );
    let st = &v["streams"][0];
    let frames = v["frames"].as_array().unwrap();
    assert_eq!(
        (st["width"].as_u64(), st["height"].as_u64()),
        (Some(W as u64), Some(H as u64))
    );
    assert_eq!(st["time_base"], format!("1/{fps}"));
    assert_eq!(frames.len(), SAMPLES * (fps as usize) / 48000);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f["best_effort_timestamp"], i);
    }
    let a=probe(t,p,&["-select_streams","a:0","-show_packets","-show_streams","-show_entries","stream=codec_name,sample_rate,channels,time_base,duration_ts:packet=pts,dts,duration,side_data_list"]);
    let q = &a["streams"][0];
    assert_eq!(q["codec_name"], "aac");
    assert_eq!(q["sample_rate"], "48000");
    assert_eq!(q["channels"], 2);
    assert_eq!(q["time_base"], "1/48000");
    assert_eq!(q["duration_ts"], SAMPLES);
    (v, a)
}
fn sound(t: &MediaTools, p: &Path) -> Vec<u8> {
    output(ff(t).arg("-i").arg(p).args([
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
fn audio(buf: &[u8]) -> Vec<[f64; 2]> {
    assert_eq!(buf.len() % 8, 0);
    buf.chunks_exact(8)
        .map(|p| {
            std::array::from_fn(|ch| {
                f32::from_le_bytes(p[ch * 4..ch * 4 + 4].try_into().unwrap()) as f64
            })
        })
        .collect()
}

fn curves(at: i64, r: &[(Recipe, i64)]) -> (f64, f64, i32) {
    let (mut flash, mut duck, mut left, mut right) = (0f64, 0f64, 0f64, 0f64);
    for &(x, p) in r {
        flash = flash.max(x.weight(at, p) * f64::from(x.flash));
        duck = duck.max(x.weight(at, p) * f64::from(x.duck));
        let c = x.weight(at, p + x.offset as i64) * x.chroma.abs() as f64;
        if x.chroma < 0 {
            left = left.max(c);
        } else {
            right = right.max(c);
        }
    }
    (
        flash,
        duck,
        if left > right {
            -(left.floor() as i32)
        } else {
            right.floor() as i32
        },
    )
}

fn picture_model(dry: &[u8], wet: &[u8], fps: u32, r: &[(Recipe, i64)]) -> (usize, usize, i32) {
    assert_eq!(dry.len(), wet.len());
    assert_eq!(dry.len(), STRIDE * SAMPLES * fps as usize / 48000);
    let (mut flashed, mut shifted, mut y_error) = (0, 0, 0);
    for (n, (a, b)) in dry
        .chunks_exact(STRIDE)
        .zip(wet.chunks_exact(STRIDE))
        .enumerate()
    {
        let (f, _, c) = curves(n as i64 * 48000 / i64::from(fps), r);
        let id = (0..9).fold(0, |acc, j| {
            acc + if b[15 * W + 34 + 12 * j] > 125 {
                1 << j
            } else {
                0
            }
        });
        assert_eq!(
            id,
            17 + PROGRAM_IN * fps as usize / 48000 + n,
            "physical barcode at {fps}/{n}"
        );
        // Stock FFmpeg's contrast=1, gamma=1 8-bit eq fast path
        // truncates brightness percent before its signed integer scale
        // (independent lavfi geq checks: .13671875 => +32 codes;
        // .09375 => +22; .001 => -1). Guard floating representations of
        // an exact integer-percent boundary on either side.
        let e = (1. + f * 0.25) * 100.;
        let add = |v: f64| (v.floor() as i32) * 511 / 200 - 256;
        let low = add(e - 1e-10);
        let high = add(e + 1e-10);
        if f == 0. {
            assert_eq!(&a[..N], &b[..N], "Y unmodified {fps}/{n}");
        } else {
            flashed += 1;
            let err = a[..N]
                .iter()
                .zip(&b[..N])
                .map(|(x, y)| {
                    let l = (i32::from(*x) + low).clamp(0, 255);
                    let h = (i32::from(*x) + high).clamp(0, 255);
                    let y = i32::from(*y);
                    (l - y).max(y - h).max(0)
                })
                .max()
                .unwrap();
            y_error = y_error.max(err);
            assert!(
                err <= 1,
                "Y luma oracle: {fps}/{n}, predicted add {low}..{high}; max residual {err}"
            );
        }
        if c != 0 {
            shifted += 1;
        }
        for plane in [N, N + UV] {
            for y in 0..H / 2 {
                for x in 0..W / 2 {
                    let orig = (x as i32 - c).clamp(0, (W / 2 - 1) as i32) as usize;
                    assert_eq!(
                        a[plane + y * W / 2 + orig],
                        b[plane + y * W / 2 + x],
                        "exact chroma {fps}/{n} at {x}/{y}, shift {c}"
                    );
                }
            }
        }
        if f == 0. && c == 0 {
            assert_eq!(a, b, "inactive sample {fps}/{n}");
        }
    }
    (flashed, shifted, y_error)
}

fn decoded_gain(dry: &[u8], wet: &[u8], r: &[(Recipe, i64)]) -> f64 {
    let a = audio(dry);
    let b = audio(wet);
    assert_eq!(a.len(), b.len());
    assert!(a.len() >= SAMPLES);
    let mut maxerr = 0.0f64;
    for center in (1024..SAMPLES - 1024).step_by(487) {
        for ch in 0..2 {
            let (mut s, mut expect, mut seen) = (0., 0., 0.);
            for i in center - 384..center + 384 {
                s += a[i][ch].powi(2);
                let (_, d, _) = curves(i as i64, r);
                expect += (a[i][ch] * (1. - d)).powi(2);
                seen += b[i][ch].powi(2);
            }
            assert!(s > 1.);
            maxerr = maxerr.max(((expect / s).sqrt() - (seen / s).sqrt()).abs());
        }
    }
    assert!(maxerr < 0.06, "post-AAC RMS-window error: {maxerr}");
    maxerr
}

fn pre_aac(
    t: &MediaTools,
    root: &Path,
    base: &Timeline,
    edit: &Timeline,
    r: &[(Recipe, i64)],
) -> f64 {
    let dir = root.join("tap");
    fs::create_dir(&dir).unwrap();
    let wrapper = dir.join("ffmpeg");
    let exe = fs::canonicalize(t.ffmpeg()).unwrap();
    symlink(t.ffmpeg().with_file_name("ffprobe"), dir.join("ffprobe")).unwrap();
    // The first command is unchanged. The separate capture replaces only
    // final mux/encode outputs on a copied production graph. Nothing is
    // appended to the inspected project's standard MP4.
    let script = format!(
        r#"#!/usr/bin/env python3
import subprocess as s, sys, pathlib
real={real:?}
dest={dest:?}
a=sys.argv[1:]
x=s.run([real,*a])
if x.returncode: sys.exit(x.returncode)
for g in ("-/filter_complex","-filter_complex_script"):
 if g in a and "[audio]" in a and "[video]" in a and "aac" in a:
  i=a.index(g); sel=pathlib.Path(a[i+1]); graph=sel.read_text()
  test=sel.with_name("analysis-only-59.graph")
  test.write_text(graph+";[video]nullsink;[audio]anull[capture]")
  result=s.run([real,*a[:i],g,str(test),"-map","[capture]","-c:a","pcm_f32le","-f","f32le",dest],stdout=s.DEVNULL)
  sys.exit(result.returncode)
"#,
        real = exe.to_str().unwrap(),
        dest = dir.join("audited.f32").to_str().unwrap()
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    // Only discover reads this variable; products of that discovery retain
    // their independently resolved local executables. Restore immediately.
    let saved = std::env::var_os("FFMPEG_DIR");
    std::env::set_var("FFMPEG_DIR", &dir);
    let tapped = MediaTools::discover();
    if let Some(x) = saved {
        std::env::set_var("FFMPEG_DIR", x);
    } else {
        std::env::remove_var("FFMPEG_DIR");
    }
    let tap = tapped.unwrap();
    let path = |x: &str| dir.join(x);
    render(&tap, base, &path("control.mp4"));
    let a = audio(&fs::read(path("audited.f32")).unwrap());
    render(&tap, edit, &path("with-impact.mp4"));
    let b = audio(&fs::read(path("audited.f32")).unwrap());
    assert_eq!((a.len(), b.len()), (SAMPLES, SAMPLES));
    let mut err = 0f64;
    for i in 0..SAMPLES {
        let (_, d, _) = curves(i as i64, r);
        for ch in 0..2 {
            assert!(
                (a[i][ch] - f64::from(audio_sample(ch, i + AUDIO_IN)) / 32768.).abs() < 3e-7,
                "input pair exact at {i}/{ch}: {:?}",
                a[i]
            );
            if d == 0. {
                assert_eq!(a[i][ch], b[i][ch]);
            }
            err = err.max((a[i][ch] * (1. - d) - b[i][ch]).abs());
        }
    }
    assert!(err < 2e-7, "pre-AAC gain error {err}");
    err
}

#[test]
fn six_authored_recipes_actual_draft_export_and_unaffected_clock() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let t = MediaTools::discover().unwrap();
    let a = root.join("two original carriers.wav");
    wav(&a);
    let all: Vec<_> = RECIPES.iter().zip(PEAKS).map(|(r, p)| (*r, p)).collect();
    assert_eq!(CATALOG.len(), all.len());
    for (r, _) in &all {
        let q = CATALOG.iter().find(|x| x.id == r.id).unwrap();
        assert_eq!(q.preset, r.preset());
        assert!([q.name_ru, q.name_en, q.description_ru, q.description_en]
            .into_iter()
            .all(|s| !s.trim().is_empty()));
    }
    let right = root.join("original staggered.kimpact");
    let left = root.join("original duck-only.kimpact");
    for (path, r, version) in [(&left, RECIPES[1], 1), (&right, ECHO_EDIT, 2)] {
        write_impact_preset_fx_new(path, &r.preset()).unwrap();
        let raw = fs::read(path).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap()["version"],
            version
        );
        assert_eq!(read_impact_preset_fx(path).unwrap(), r.preset());
        assert!(write_impact_preset_fx_new(path, &RECIPES[0].preset()).is_err());
        assert_eq!(fs::read(path).unwrap(), raw);
    }
    for fps in [24, 60, 120] {
        let v = root.join(format!("own-{fps}.mp4"));
        video(&t, &v, fps);
        let source = probe(
            &t,
            &v,
            &[
                "-select_streams",
                "v:0",
                "-show_streams",
                "-show_frames",
                "-show_entries",
                "stream=time_base:frame=best_effort_timestamp",
            ],
        );
        assert_eq!(source["streams"][0]["time_base"], "1/120000");
        let p = source["frames"].as_array().unwrap();
        assert_eq!(p.len(), 3 * fps as usize);
        for (i, x) in p.iter().enumerate() {
            assert_eq!(x["best_effort_timestamp"], 120000 * i / fps as usize);
        }
        let base = make(&t, &v, &a, fps);
        let mut cur = base.clone();
        let control = root.join(format!("normal-{fps}.mp4"));
        let installed = root.join(format!("six-{fps}.mp4"));
        let edited = root.join(format!("edited-{fps}.mp4"));
        let project: PathBuf = root.join(format!("Test-{fps}.kadrs"));
        base.save(&project).unwrap();
        let saved = fs::read(&project).unwrap();
        let original_preserved = (fs::read(&a).unwrap(), fs::read(&v).unwrap());
        let mut reviews = vec![];
        for (j, &(r, peak)) in all.iter().enumerate() {
            let before = cur.clone();
            let def = CATALOG.iter().find(|x| x.id == r.id).unwrap().preset;
            let d = CatalogDraft::new(&cur, peak as u64, def).unwrap();
            let candidate = d.preview_timeline(&cur).unwrap();
            assert_eq!(d.preset(), def);
            assert_eq!(d.pulse().peak_sample, peak as u64);
            assert_eq!(
                (&candidate.base, &candidate.audio),
                (&base.base, &base.audio)
            );
            assert_eq!(candidate.impact_pulses.len(), j + 1);
            let result =
                render_impact_catalog_ab(&t, &cur, &candidate, d.pulse().id, &RUN).unwrap();
            if r.flash == 0. && r.chroma == 0 {
                assert!(result.is_none());
            } else {
                let ab = result.unwrap();
                assert_eq!((ab.width, ab.height, ab.fps), (W as u32, H as u32, fps));
                let at = ab.frame as i64 * 48000 / i64::from(fps);
                let (f, _, c) = curves(at, &[(r, peak)]);
                assert!(f > 0. || c != 0, "unaffected A/B frame {}", ab.frame);
                assert_eq!(ab.before.len(), W * H * 4);
                assert_eq!(ab.after.len(), W * H * 4);
                assert_ne!(ab.before, ab.after, "actual A/B is not a mock");
                reviews.push((r.id, ab.frame));
            }
            // Reject is simply discarding the wholly detached candidate.
            assert_eq!(cur, before);
            assert_eq!(fs::read(&project).unwrap(), saved);
            assert_eq!(d.apply(&mut cur).unwrap(), d.pulse().id);
            assert_eq!(cur, candidate);
            assert!(d.apply(&mut cur).is_err());
            assert_eq!(cur, candidate);
        }
        assert!(CatalogDraft::new(&base, SAMPLES as u64, RECIPES[0].preset()).is_err());
        let mut zero = RECIPES[0].preset();
        zero.shape.flash = 0.;
        assert!(CatalogDraft::new(&base, 0, zero).is_err());
        let mut nan = RECIPES[5].preset();
        nan.shape.duck = f32::NAN;
        assert!(CatalogDraft::new(&base, 0, nan).is_err());
        let mut changed = base.clone();
        changed.audio[0].gain = 0.75;
        let stale = CatalogDraft::new(&base, PEAKS[0] as u64, RECIPES[0].preset()).unwrap();
        let old = changed.clone();
        assert!(stale.apply(&mut changed).is_err());
        assert_eq!(changed, old);
        let mut invalid = cur.clone();
        invalid.audio[0].gain = 0.25;
        assert!(
            render_impact_catalog_ab(&t, &base, &invalid, cur.impact_pulses[0].id, &RUN).is_err()
        );
        let mut capped = base.clone();
        capped
            .set_impact_pulses(
                (0..16)
                    .map(|i| {
                        ImpactPulse::from_preset(100 + i, 20000 + i, RECIPES[0].preset().shape)
                            .unwrap()
                    })
                    .collect(),
            )
            .unwrap();
        assert!(CatalogDraft::new(&capped, 20000, RECIPES[0].preset()).is_err());
        let mut beyond = base.clone();
        beyond.base.fps = 30;
        assert!(CatalogDraft::new(&beyond, 20000, RECIPES[0].preset()).is_err());
        render(&t, &base, &control);
        render(&t, &cur, &installed);
        assert_eq!(clock(&t, &control, fps), clock(&t, &installed, fps));
        let dry = physical_video(&t, &control);
        let wet = physical_video(&t, &installed);
        let identical_clock_different_signal = (sound(&t, &control), sound(&t, &installed));
        assert_ne!(
            identical_clock_different_signal.0,
            identical_clock_different_signal.1
        );
        let got = picture_model(&dry, &wet, fps, &all);
        let gain = decoded_gain(
            &identical_clock_different_signal.0,
            &identical_clock_different_signal.1,
            &all,
        );
        // A second draft from the same preset changes both the sample peak and
        // channel internals. The canonical entry remains the original recipe.
        let mut replacement = base.clone();
        for &(r, p) in &all[..5] {
            CatalogDraft::new(&replacement, p as u64, r.preset())
                .unwrap()
                .apply(&mut replacement)
                .unwrap();
        }
        CatalogDraft::new(&replacement, EDIT_PEAK as u64, ECHO_EDIT.preset())
            .unwrap()
            .apply(&mut replacement)
            .unwrap();
        let combined = all[..5]
            .iter()
            .copied()
            .chain([(ECHO_EDIT, EDIT_PEAK)])
            .collect::<Vec<_>>();
        render(&t, &replacement, &edited);
        assert_eq!(clock(&t, &control, fps), clock(&t, &edited, fps));
        let ew = physical_video(&t, &edited);
        assert_ne!(ew, wet);
        let got2 = picture_model(&dry, &ew, fps, &combined);
        let gain2 = decoded_gain(
            &identical_clock_different_signal.0,
            &sound(&t, &edited),
            &combined,
        );
        assert_eq!(fs::read(&project).unwrap(), saved);
        assert_eq!(
            (fs::read(&a).unwrap(), fs::read(&v).unwrap()),
            original_preserved
        );
        let re = root.join(format!("Reloaded-{fps}.kadrs"));
        replacement.save(&re).unwrap();
        assert_eq!(Timeline::load(&re).unwrap(), replacement);
        let pre = if fps == 120 {
            Some(pre_aac(&t, root, &base, &replacement, &combined))
        } else {
            None
        };
        println!("{fps} fps actual A/B {reviews:?}, exact original vs installed and edited MP4 clocks; frames 3×{}, flash/chroma/maxY {got:?}/{got2:?}; max post-AAC window error {gain:0.6}/{gain2:0.6}; pre-AAC error {pre:?}",SAMPLES*fps as usize/48000);
    }
}
