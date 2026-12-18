//! Independent, live FFmpeg and Kadrs preview/encoder integration. Sources
//! carry a synthetic coordinate chart, moving geometry, frame IDs and stereo.
use kadrs::{
    compose::{render_draft_proxies, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    proxy_cache::{ProxyCache, ProxySize},
    proxy_probe::ProxyUnsupported,
    retime::Retime,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    process::{Command, Output},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

const FPS: usize = 60;
const W: usize = 512;
const H: usize = 288;
const ONE_X_FRAMES: usize = 54;
const FRAMES: usize = 63;

fn run(c: &mut Command) -> Output {
    let output = c.output().unwrap_or_else(|e| panic!("start {c:?}: {e}"));
    assert!(
        output.status.success(),
        "{c:?} => {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn fft(tools: &MediaTools) -> Command {
    let mut ff = Command::new(tools.ffmpeg());
    ff.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    ff
}

fn probe(tools: &MediaTools, media: &Path, args: &[&str]) -> Value {
    let neighbor = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut ff = if neighbor.is_file() {
        Command::new(neighbor)
    } else {
        Command::new("ffprobe")
    };
    serde_json::from_slice(
        &run(ff
            .args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(media))
        .stdout,
    )
    .unwrap()
}

fn integer(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("expected integer in ffprobe field {v}"))
}

fn decimal(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("expected numeric ffprobe field {v}"))
}

fn source(tools: &MediaTools, out: &Path) {
    let mut vf = String::from("setsar=1,drawbox=x=22:y=30:w=680:h=100:color=black:t=fill");
    for bit in 0..8 {
        let start = 32 + bit * 78;
        let mask = 1 << bit;
        vf.push_str(&format!(
            ",drawbox=x={start}:y=43:w=64:h=74:color=white:t=fill:enable='bitand(n,{mask})'"
        ));
    }
    vf.push_str(
        ",drawbox=x=1500:y=160:w=220:h=220:color=red:t=fill,\
         drawbox=x=148:y=835:w=220:h=185:color=cyan:t=fill,\
         drawbox=x=1150:y=710:w=300:h=150:color=white:t=fill",
    );
    for x in (1150..1450).step_by(4) {
        vf.push_str(&format!(
            ",drawbox=x={x}:y=710:w=2:h=150:color=black:t=fill"
        ));
    }
    let sound =
        "aevalsrc=0.16*sin(2*PI*439*t)+0.04*sin(2*PI*887*t)|0.10*sin(2*PI*613*t):s=48000:d=3.3";
    run(fft(tools)
        .args([
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=1920x1080:r=60:d=3.3",
            "-f",
            "lavfi",
            "-i",
            sound,
            "-vf",
            &vf,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-threads:v",
            "3",
            "-preset",
            "ultrafast",
            "-crf",
            "19",
            "-bf",
            "0",
            "-g",
            "60",
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_primaries",
            "bt709",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "alac",
        ])
        .arg(out));
}

fn draft_timeline(tools: &MediaTools, source: &Path) -> (Timeline, u64, u64) {
    let media = tools.probe(source).unwrap();
    assert!(media.has_audio);
    assert_eq!(media.duration_ms, 3300);
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = FPS as u32;
    let live = cut.append_video(media.clone()).unwrap();
    let speed = cut.append_video(media).unwrap();
    // 2017 ms is not a native frame timestamp and forces pre-input seeking.
    cut.base.trim(0, 2017, 2917).unwrap();
    cut.base.trim(1, 2900, 3200).unwrap();
    cut.set_primary_retime(speed, Retime::Forward { speed: 2.0 })
        .unwrap();
    assert_eq!(cut.duration_ms(), 1050);
    cut.validate().unwrap();
    (cut, live, speed)
}

fn decoded(tools: &MediaTools, media: &Path, pixel_format: &str, fit: bool) -> Vec<u8> {
    let mut ff = fft(tools);
    ff.args(["-threads", "2", "-i"]).arg(media).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
    ]);
    if fit {
        ff.args(["-vf", "scale=512:288:flags=area", "-filter_threads", "1"]);
    }
    run(ff.args([
        "-pix_fmt",
        pixel_format,
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout
}

fn ids(frames: &[u8]) -> Vec<u8> {
    assert_eq!(frames.len() % (W * H), 0);
    frames
        .chunks_exact(W * H)
        .map(|frame| {
            (0..8).fold(0, |id, bit| {
                let x = ((32 + bit * 78 + 32) * W) / 1920;
                let y = 80 * H / 1080;
                let mut sum = 0;
                for yy in y - 2..=y + 2 {
                    for xx in x - 2..=x + 2 {
                        sum += usize::from(frame[yy * W + xx]);
                    }
                }
                id | (u8::from(sum / 25 >= 128) << bit)
            })
        })
        .collect()
}

fn rgb_patch(frame: &[u8], x: usize, y: usize) -> [u32; 3] {
    let mut rgb = [0; 3];
    for yy in y - 3..=y + 3 {
        for xx in x - 3..=x + 3 {
            for c in 0..3 {
                rgb[c] += u32::from(frame[(yy * W + xx) * 3 + c]);
            }
        }
    }
    rgb.map(|sum| sum / 49)
}

fn geometry(first: &[u8]) -> ([u32; 3], [u32; 3]) {
    let red = rgb_patch(first, 1610 * W / 1920, 270 * H / 1080);
    let cyan = rgb_patch(first, 258 * W / 1920, 927 * H / 1080);
    assert!(red[0] > 170 && red[1] < 65 && red[2] < 65, "{red:?}");
    assert!(cyan[0] < 65 && cyan[1] > 165 && cyan[2] > 165, "{cyan:?}");
    (red, cyan)
}

fn video_pts(tools: &MediaTools, p: &Path, v: &Value) -> Vec<i64> {
    let (a, b) = v["time_base"].as_str().unwrap().split_once('/').unwrap();
    let (num, den): (i64, i64) = (a.parse().unwrap(), b.parse().unwrap());
    let f = probe(
        tools,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=best_effort_timestamp",
        ],
    );
    let pts: Vec<_> = f["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| integer(&f["best_effort_timestamp"]))
        .collect();
    for (i, ts) in pts.iter().enumerate() {
        assert_eq!(
            ts * num * FPS as i64,
            i as i64 * den,
            "non-CFR PTS at frame {i}"
        );
    }
    pts
}

fn av(tools: &MediaTools, p: &Path) -> (Vec<i64>, Value, Vec<u8>) {
    let meta = probe(tools, p, &["-show_streams"]);
    let v = &meta["streams"][0];
    let a = &meta["streams"][1];
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(
        (integer(&v["width"]), integer(&v["height"])),
        (W as i64, H as i64)
    );
    assert_eq!(v["r_frame_rate"], format!("{FPS}/1"));
    assert_eq!(integer(&v["nb_frames"]), FRAMES as i64);
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(integer(&a["sample_rate"]), 48_000);
    assert_eq!(integer(&a["channels"]), 2);
    for stream in [a, v] {
        assert_eq!(decimal(&stream["start_time"]), 0.0);
        assert_eq!(decimal(&stream["duration"]), 1.05);
    }
    let pts = video_pts(tools, p, v);
    assert_eq!(pts.len(), FRAMES);
    let packets = probe(
        tools,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_entries",
            "packet=pts,duration,size,flags",
        ],
    );
    let pcm = run(fft(tools).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))
    .stdout;
    assert!(pcm.len() >= 48_000 * 105 * 4 / 100);
    let energy = pcm
        .chunks_exact(2)
        .map(|s| f64::from(i16::from_le_bytes(s.try_into().unwrap())).powi(2))
        .sum::<f64>();
    assert!((energy / (pcm.len() / 2) as f64).sqrt() > 900.0);
    (pts, packets, pcm)
}

fn full(tools: &MediaTools, draft: &Timeline, p: &Path) {
    let settings = ExportSettings {
        width: 1920,
        height: 1080,
        fps: 60,
        video_rate: VideoRate::Crf(17),
        ..ExportSettings::from_timeline(draft)
    };
    render_with_settings(tools, draft, p, &settings, |_| {})
        .unwrap_or_else(|e| panic!("full original export {p:?}: {e:#}"));
}

fn stripes_contrast(tools: &MediaTools, path: &Path) -> f64 {
    let raw = run(fft(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-vf",
        "crop=240:80:1180:740",
        "-frames:v",
        "1",
        "-pix_fmt",
        "gray",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(raw.len(), 240 * 80);
    raw.chunks_exact(240)
        .map(|row| {
            row.windows(2)
                .map(|p| u8::abs_diff(p[0], p[1]) as f64)
                .sum::<f64>()
        })
        .sum::<f64>()
        / (239.0 * 80.0)
}

#[test]
fn actual_proxy_preserves_native_draft_samples_and_full_never_reads_it() {
    let tools = MediaTools::discover().expect("FFmpeg/ffprobe required for media E2E");
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path();
    let media = dir.join("Motion Rich 1080p60 Native.mp4");
    source(&tools, &media);
    let (cut, native_id, speed_id) = draft_timeline(&tools, &media);
    let source_path = cut.base.clips[0].media.path.clone();
    let v = probe(&tools, &media, &["-show_streams"]);
    assert_eq!(
        (
            v["streams"][0]["width"].as_u64(),
            v["streams"][0]["height"].as_u64()
        ),
        (Some(1920), Some(1080))
    );
    assert_eq!(video_pts(&tools, &media, &v["streams"][0]).len(), 198);

    let cache = ProxyCache::new().unwrap();
    let cancel = AtomicBool::new(false);
    let t = Instant::now();
    let mut progress = Vec::new();
    let entry = cache
        .generate(&tools, &source_path, ProxySize::P360, &cancel, |p| {
            progress.push(p)
        })
        .unwrap_or_else(|e| panic!("real proxy generation: {e:#}"));
    let generation = t.elapsed();
    assert!(entry.valid_for(&source_path));
    assert_ne!(entry.path(), source_path);
    assert_eq!(
        cache.lookup(&source_path, ProxySize::P360).unwrap().path(),
        entry.path()
    );
    assert!(progress.windows(2).all(|p| p[0] <= p[1]));
    assert_eq!(progress.last().copied(), Some(1.0));
    let cache_path = entry.path().to_path_buf();
    let proxy_bytes = fs::metadata(&cache_path).unwrap().len();
    let vp = probe(&tools, &cache_path, &["-show_streams"]);
    let streams = vp["streams"].as_array().unwrap();
    assert_eq!(
        streams.len(),
        1,
        "proxy is video only; original supplies sound"
    );
    assert_eq!(
        (streams[0]["width"].as_u64(), streams[0]["height"].as_u64()),
        (Some(640), Some(360))
    );
    assert_eq!(streams[0]["r_frame_rate"], "60/1");
    assert_eq!(video_pts(&tools, &cache_path, &streams[0]).len(), 198);
    let entries = BTreeMap::from([(source_path.clone(), entry)]);
    let empty = BTreeMap::new();

    let draft = dir.join("draft original.mp4");
    let proxy = dir.join("draft proxy.mp4");
    assert!(
        render_draft_proxies(&tools, &cut, &draft, &empty, &cancel, |_| {})
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        render_draft_proxies(&tools, &cut, &proxy, &entries, &cancel, |_| {}).unwrap(),
        vec![native_id],
        "same source on a 2× clip #{speed_id} must not use a proxy"
    );
    let a = av(&tools, &draft);
    let b = av(&tools, &proxy);
    assert_eq!(
        a, b,
        "video PTS, AAC packet clock and non-quiet PCM must match"
    );
    let raw = decoded(&tools, &draft, "gray", false);
    let low = decoded(&tools, &proxy, "gray", false);
    let original_ids = ids(&raw);
    let proxy_ids = ids(&low);
    assert_eq!(original_ids.len(), FRAMES);
    assert_eq!(
        proxy_ids, original_ids,
        "every visible ordinal must survive the proxy path"
    );
    assert_eq!(original_ids[0], 121, "first active source frame at 2017 ms");
    for (n, &source_id) in original_ids[..ONE_X_FRAMES].iter().enumerate() {
        assert_eq!(usize::from(source_id), 121 + n, "native frame {n}");
    }
    let original_xy = geometry(&decoded(&tools, &draft, "rgb24", false)[..3 * W * H]);
    let proxy_xy = geometry(&decoded(&tools, &proxy, "rgb24", false)[..3 * W * H]);
    assert!(original_xy
        .0
        .into_iter()
        .zip(proxy_xy.0)
        .all(|(a, b)| a.abs_diff(b) < 12));
    assert!(original_xy
        .1
        .into_iter()
        .zip(proxy_xy.1)
        .all(|(a, b)| a.abs_diff(b) < 12));
    assert_ne!(
        raw, low,
        "a reduced and encoded source must not be a fake success"
    );

    // Alternate order and compare the same composition/output. No timing
    // assertions: these medians are measurements, not realtime promises.
    let mut warm = [Vec::<Duration>::new(), Vec::<Duration>::new()];
    for (repeat, order) in [[0, 1], [1, 0], [0, 1]].into_iter().enumerate() {
        for mode in order {
            let p = dir.join(format!("warm {repeat} mode {mode}.mp4"));
            let t = Instant::now();
            let chosen = render_draft_proxies(
                &tools,
                &cut,
                &p,
                if mode == 0 { &empty } else { &entries },
                &cancel,
                |_| {},
            )
            .unwrap();
            warm[mode].push(t.elapsed());
            if mode == 0 {
                assert!(chosen.is_empty());
            } else {
                assert_eq!(chosen, [native_id]);
            }
            fs::remove_file(p).unwrap();
        }
    }
    for values in &mut warm {
        values.sort();
    }

    let full_1 = dir.join("full original before removal.mp4");
    full(&tools, &cut, &full_1);
    let v = probe(&tools, &full_1, &["-show_streams"]);
    assert_eq!(
        (
            v["streams"][0]["width"].as_u64(),
            v["streams"][0]["height"].as_u64()
        ),
        (Some(1920), Some(1080))
    );
    assert_eq!(ids(&decoded(&tools, &full_1, "gray", true)), original_ids);
    assert!(
        stripes_contrast(&tools, &full_1) > 85.0,
        "Full must preserve two-pixel source detail"
    );

    fs::remove_file(&cache_path).unwrap();
    assert!(cache.lookup(&source_path, ProxySize::P360).is_none());
    let missing = dir.join("draft missing proxy.mp4");
    assert!(
        render_draft_proxies(&tools, &cut, &missing, &entries, &cancel, |_| {})
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs::read(&missing).unwrap(), fs::read(&draft).unwrap());

    // Regenerate first so stale identity is separate from missing media.
    // Append a legal MP4 padding box to the private fixture, not user media.
    let fresh = cache
        .generate(&tools, &source_path, ProxySize::P360, &cancel, |_| {})
        .unwrap();
    assert!(fresh.path().is_file() && fresh.valid_for(&source_path));
    let old = BTreeMap::from([(source_path.clone(), fresh)]);
    OpenOptions::new()
        .append(true)
        .open(&source_path)
        .unwrap()
        .write_all(b"\0\0\0\x08free")
        .unwrap();
    assert!(cache.lookup(&source_path, ProxySize::P360).is_none());
    assert!(
        old[&source_path].path().is_file(),
        "independent of a missing cache"
    );
    let stale = dir.join("draft stale proxy.mp4");
    assert!(
        render_draft_proxies(&tools, &cut, &stale, &old, &cancel, |_| {})
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs::read(&stale).unwrap(), fs::read(&draft).unwrap());

    fs::remove_file(old[&source_path].path()).unwrap();
    drop(old);
    drop(cache);
    let full_2 = dir.join("full original after removal.mp4");
    full(&tools, &cut, &full_2);
    assert_eq!(fs::read(&full_2).unwrap(), fs::read(&full_1).unwrap());

    println!(
        "real 1080p60: 198 source/cache samples; trim 2017ms IDs {:?} .. {:?}, {FRAMES} Draft PTS, {} identical PCM bytes, 2× #{speed_id} original; landmarks {original_xy:?}/{proxy_xy:?}; generation {:.3}s / {} bytes; warm 512×288 original/proxy median {:.3}/{:.3}s (cold not included); Full identical after missing/stale removal",
        &original_ids[..4],&original_ids[ONE_X_FRAMES-4..ONE_X_FRAMES],a.2.len(),
        generation.as_secs_f64(),proxy_bytes,warm[0][1].as_secs_f64(),warm[1][1].as_secs_f64(),
    );
}

#[test]
fn rotation_is_ineligible_and_draft_uses_correct_original_orientation() {
    let tools = MediaTools::discover().expect("FFmpeg/ffprobe required for media E2E");
    let temp = tempfile::tempdir().unwrap();
    let unrotated = temp.path().join("coded landscape.mp4");
    let rotated = temp.path().join("display portrait.mp4");
    run(fft(&tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=854x480:r=60:d=0.5",
            "-vf",
            "setsar=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads:v",
            "2",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_primaries",
            "bt709",
        ])
        .arg(&unrotated));
    run(fft(&tools)
        .args(["-display_rotation", "90", "-i"])
        .arg(&unrotated)
        .args(["-map", "0:v:0", "-c", "copy"])
        .arg(&rotated));
    let meta = probe(&tools, &rotated, &["-show_streams"]);
    assert_eq!(
        integer(&meta["streams"][0]["side_data_list"][0]["rotation"]).abs(),
        90
    );
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = FPS as u32;
    cut.append_video(tools.probe(&rotated).unwrap()).unwrap();
    let c = AtomicBool::new(false);
    let cache = ProxyCache::new().unwrap();
    let error = cache
        .generate(&tools, &rotated, ProxySize::P360, &c, |_| {})
        .err()
        .expect("display rotation cannot be cached");
    assert!(
        error.downcast_ref::<ProxyUnsupported>().is_some(),
        "{error:#}"
    );
    assert!(cache.lookup(&rotated, ProxySize::P360).is_none());
    let legacy = temp.path().join("original draft fallback.mp4");
    let actual = temp.path().join("router rotation fallback.mp4");
    kadrs::compose::render(&tools, &cut, &legacy, |_| {}).unwrap();
    assert!(
        render_draft_proxies(&tools, &cut, &actual, &BTreeMap::new(), &c, |_| {})
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs::read(&actual).unwrap(), fs::read(&legacy).unwrap());
    let frames = decoded(&tools, &actual, "rgb24", false);
    let first = &frames[..W * H * 3];
    let left = rgb_patch(first, 45, H / 2);
    let center = rgb_patch(first, W / 2, H / 2);
    assert!(
        left.into_iter().all(|c| c < 10) && center[0] > 180,
        "rotated original must letterbox portrait, got {left:?}/{center:?}"
    );
}
