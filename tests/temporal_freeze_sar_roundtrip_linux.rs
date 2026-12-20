//! Physical stock export and normal saved-project reimport for explicit square SAR.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_freeze_map::prepare_temporal_freeze_coverage,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 96;
const Y: usize = WIDTH * HEIGHT;
const UV: usize = Y / 4;
const FRAME: usize = Y + 2 * UV;
const STROKE: u64 = 10;
const COLOUR: &str =
    "setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709";
const FIXED_COLOUR: [(&str, &str); 4] = [
    ("color_range", "tv"),
    ("color_primaries", "bt709"),
    ("color_transfer", "bt709"),
    ("color_space", "bt709"),
];

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = Command::new(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}

fn raw_input(c: &mut Command, fps: u32) -> &mut Command {
    c.args(["-f", "rawvideo", "-pixel_format", "yuv420p"])
        .arg("-video_size")
        .arg(format!("{WIDTH}x{HEIGHT}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args(["-i", "pipe:0"])
}

fn encode_reference(c: &mut Command) -> &mut Command {
    c.args([
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-qp",
        "0",
        "-bf",
        "0",
        "-threads:v",
        "1",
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
        "-movflags",
        "+write_colr",
    ])
}

fn with_input(c: &mut Command, bytes: &[u8]) -> Result<()> {
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    // Save an EPIPE long enough to show the actual FFmpeg error. Input is
    // fixed by the synthetic fixture and never spans more than two seconds.
    let write = child
        .stdin
        .take()
        .context("missing raw stdin")?
        .write_all(bytes);
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    write?;
    Ok(())
}

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let result = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        result.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

fn probe(tools: &MediaTools, media: &Path, args: &[&str]) -> Result<Value> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&run(Command::new(bin)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(media))?)?)
}

fn authored_video(fps: u32) -> Vec<u8> {
    let mut bytes = vec![0; fps as usize * 2 * FRAME];
    for (n, frame) in bytes.chunks_exact_mut(FRAME).enumerate() {
        frame[..Y].fill((33 + (n % 2) * 144 + n / 8) as u8);
        frame[Y..Y + UV].fill((40 + (n * 29 % 170)) as u8);
        frame[Y + UV..].fill((200 - (n * 31 % 155)) as u8);
        // Independent, complemented 8-bit ordinal rails. The edited disk is
        // over 20 pixels away. Both clip clocks must preserve these IDs.
        for (start_y, code) in [(7, n), (80, 255 - n)] {
            for bit in 0..10 {
                let on = match bit {
                    0 => true,
                    1 => false,
                    k => ((code >> (k - 2)) & 1) != 0,
                };
                let x = 20 + 8 * bit;
                for y in start_y..start_y + 8 {
                    frame[y * WIDTH + x..y * WIDTH + x + 8].fill(if on { 212 } else { 23 });
                }
            }
        }
    }
    bytes
}

fn make_original(tools: &MediaTools, output: &Path, fps: u32, frames: &[u8]) -> Result<()> {
    let mut c = ffmpeg(tools);
    raw_input(&mut c, fps).args([
        "-f", "lavfi", "-i",
        "aevalsrc=0.28*sin(2*PI*501*t)+0.04*sin(2*PI*83*t)|0.10*sin(2*PI*719*t):s=48000:d=2:c=stereo",
        "-map", "0:v:0", "-map", "1:a:0", "-vf",
    ]);
    c.arg(format!("setsar=1,{COLOUR}"));
    encode_reference(&mut c)
        .args(["-c:a", "pcm_s16le"])
        .arg(output);
    with_input(&mut c, frames)
}

fn decode_yuv(tools: &MediaTools, media: &Path, count: usize) -> Result<Vec<u8>> {
    let decoded = run(ffmpeg(tools).arg("-i").arg(media).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(decoded.len(), count * FRAME, "{media:?}");
    Ok(decoded)
}

fn integer(v: &Value) -> Result<i128> {
    if let Some(text) = v.as_str() {
        return Ok(text.parse()?);
    }
    Ok(i128::from(v.as_i64().context("expected exact integer")?))
}

fn video_clock(
    tools: &MediaTools,
    media: &Path,
    fps: u32,
    count: usize,
    explicit_sar: bool,
) -> Result<()> {
    let data = probe(tools, media, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        concat!(
            "stream=codec_name,field_order,width,height,pix_fmt,time_base,start_pts,duration_ts,",
            "sample_aspect_ratio,display_aspect_ratio,color_range,color_space,color_transfer,color_primaries:",
            "frame=pts,duration,pkt_duration,width,height,pix_fmt,sample_aspect_ratio,",
            "interlaced_frame,color_range,color_space,color_transfer,color_primaries"
        ),
    ])?;
    let stream = &data["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["field_order"], "progressive");
    assert_eq!(integer(&stream["start_pts"])?, 0);
    if explicit_sar {
        assert_eq!(stream["display_aspect_ratio"], "5:3", "{media:?}");
    } else {
        assert!(
            stream["display_aspect_ratio"].is_null() || stream["display_aspect_ratio"] == "N/A"
        );
    }
    let assert_picture = |row: &Value| -> Result<()> {
        assert_eq!(
            (integer(&row["width"])?, integer(&row["height"])?),
            (WIDTH as i128, HEIGHT as i128)
        );
        assert_eq!(row["pix_fmt"], "yuv420p");
        for (key, value) in FIXED_COLOUR {
            assert_eq!(row[key], value, "{media:?} {key}");
        }
        let sar = &row["sample_aspect_ratio"];
        if explicit_sar {
            assert_eq!(sar, "1:1", "{media:?}");
        } else {
            assert!(
                sar.is_null() || sar == "N/A" || sar == "0:1",
                "{media:?} {sar:?}"
            );
        }
        Ok(())
    };
    assert_picture(stream)?;
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    assert!(a > 0 && b > 0);
    let step = a * i128::from(fps);
    assert_eq!(integer(&stream["duration_ts"])? * step, count as i128 * b);
    let frames = data["frames"].as_array().context("decoded frame list")?;
    assert_eq!(frames.len(), count);
    for (ordinal, frame) in frames.iter().enumerate() {
        assert_picture(frame)?;
        assert_eq!(integer(&frame["interlaced_frame"])?, 0);
        let duration = frame.get("duration").unwrap_or(&frame["pkt_duration"]);
        assert_eq!(
            integer(duration)? * step,
            b,
            "{media:?} duration at {ordinal}"
        );
        assert_eq!(
            integer(&frame["pts"])? * step,
            ordinal as i128 * b,
            "{media:?} PTS at {ordinal}"
        );
    }
    Ok(())
}

fn check_sps(tools: &MediaTools, media: &Path, explicit_sar: bool) -> Result<()> {
    // Parse actual in-band/extradata SPS syntax with FFmpeg's bitstream
    // inspector. A guessed/default container DAR cannot satisfy this check.
    let mut c = ffmpeg(tools);
    let out = c
        .args(["-loglevel", "info", "-i"])
        .arg(media)
        .args([
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-bsf:v",
            "trace_headers",
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ])
        .output()?;
    let log = String::from_utf8_lossy(&out.stderr);
    ensure!(
        out.status.success(),
        "H.264 SPS trace failed for {media:?}: {log}"
    );
    let values = |field: &str| -> Result<Vec<u8>> {
        log.lines()
            .filter(|line| line.split_ascii_whitespace().any(|token| token == field))
            .map(|line| {
                Ok(line
                    .rsplit_once('=')
                    .context("trace value")?
                    .1
                    .trim()
                    .parse()?)
            })
            .collect()
    };
    let present = values("aspect_ratio_info_present_flag")?;
    assert!(!present.is_empty(), "expected actual SPS in {media:?}");
    assert!(
        present.iter().all(|&value| value == u8::from(explicit_sar)),
        "{media:?} {present:?}"
    );
    let idc = values("aspect_ratio_idc")?;
    if explicit_sar {
        assert_eq!(idc, vec![1; present.len()], "{media:?}");
    } else {
        assert!(idc.is_empty(), "{media:?}");
    }
    Ok(())
}

fn boxes(mut payload: &[u8]) -> Result<Vec<([u8; 4], &[u8])>> {
    let mut result = Vec::new();
    while !payload.is_empty() {
        ensure!(payload.len() >= 8, "truncated MP4 box header");
        let n = u32::from_be_bytes(payload[..4].try_into()?);
        let kind = payload[4..8].try_into()?;
        let (size, header) = match n {
            0 => (payload.len(), 8),
            1 => (
                usize::try_from(u64::from_be_bytes(
                    payload
                        .get(8..16)
                        .context("truncated MP4 large box")?
                        .try_into()?,
                ))?,
                16,
            ),
            value => (value as usize, 8),
        };
        ensure!(
            (header..=payload.len()).contains(&size),
            "MP4 box exceeds parent"
        );
        result.push((kind, &payload[header..size]));
        payload = &payload[size..];
    }
    Ok(result)
}

fn box_named<'a>(payload: &'a [u8], name: &[u8; 4]) -> Result<&'a [u8]> {
    boxes(payload)?
        .into_iter()
        .find_map(|(kind, inner)| (&kind == name).then_some(inner))
        .context("missing MP4 box")
}

fn check_optional_mp4_pasp(media: &Path, explicit_sar: bool) -> Result<()> {
    let bytes = fs::read(media)?;
    let moov = box_named(&bytes, b"moov")?;
    let mut video_entries = 0;
    for (_, track) in boxes(moov)?.into_iter().filter(|(kind, _)| kind == b"trak") {
        let mdia = box_named(track, b"mdia")?;
        let stbl = box_named(box_named(mdia, b"minf")?, b"stbl")?;
        let stsd = box_named(stbl, b"stsd")?;
        // Skip FullBox version/flags and entry_count before actual entries.
        for (kind, desc) in boxes(stsd.get(8..).context("truncated sample descriptions")?)? {
            if &kind != b"avc1" && &kind != b"avc3" {
                continue;
            }
            video_entries += 1;
            // VisualSampleEntry's fixed 78-byte body precedes child boxes.
            for (_, pasp) in boxes(desc.get(78..).context("truncated visual sample entry")?)?
                .into_iter()
                .filter(|(child, _)| child == b"pasp")
            {
                assert!(
                    explicit_sar,
                    "unexpected container SAR on the missing-SAR control"
                );
                assert_eq!(pasp.len(), 8);
                let a = u32::from_be_bytes(pasp[..4].try_into()?);
                let b = u32::from_be_bytes(pasp[4..].try_into()?);
                assert!(a != 0 && a == b, "{media:?} pasp {a}:{b}");
            }
        }
    }
    assert_eq!(video_entries, 1, "{media:?}");
    Ok(())
}

fn digest_audio(tools: &MediaTools, path: &Path) -> Result<(Value, Vec<u8>)> {
    let clock = probe(
        tools,
        path,
        &[
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_streams",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            concat!(
                "stream=codec_name,channels,sample_rate,time_base,start_pts,duration_ts:",
                "packet=pts,dts,duration,size,data_hash,side_data_list:",
                "packet_side_data=side_data_type,skip_samples,discard_padding"
            ),
        ],
    )?;
    let stream = &clock["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(integer(&stream["sample_rate"])?, 48_000);
    assert_eq!(integer(&stream["channels"])?, 2);
    assert_eq!(stream["time_base"], "1/48000");
    assert_eq!(integer(&stream["start_pts"])?, 0);
    assert_eq!(integer(&stream["duration_ts"])?, 72_000);
    let packets = clock["packets"].as_array().context("AAC packets")?;
    assert!(packets.len() >= 70);
    assert_eq!(integer(&packets[0]["pts"])?, -1024);
    assert_eq!(
        integer(&packets[0]["side_data_list"][0]["skip_samples"])?,
        1024
    );
    assert!(packets
        .iter()
        .all(|packet| packet["data_hash"].as_str().is_some_and(|s| s.len() == 71)));
    let pcm = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!(pcm.len() % 4 == 0 && (72_000..73_024).contains(&(pcm.len() / 4)));
    assert!(pcm.chunks_exact(4).any(|p| {
        let l = i16::from_le_bytes([p[0], p[1]]);
        let r = i16::from_le_bytes([p[2], p[3]]);
        l.unsigned_abs() > 2_000 && l.abs_diff(r) > 1_000
    }));
    Ok((clock, pcm))
}

fn rails(frame: &[u8], y: usize) -> usize {
    let sample = |bit: usize| frame[y * WIDTH + 24 + 8 * bit];
    assert_eq!((sample(0), sample(1)), (212, 23));
    (0..8).fold(0, |code, bit| {
        let value = sample(bit + 2);
        assert!(matches!(value, 23 | 212));
        code | (usize::from(value == 212) << bit)
    })
}

fn hard_mask() -> Vec<u8> {
    // Author point (.5,.5) maps to (79.5,47.5). In doubled
    // integer coordinates the radius is 24. No production helpers.
    (0..Y)
        .map(|p| {
            let dx = 2 * (p % WIDTH) as i32 + 1 - WIDTH as i32;
            let dy = 2 * (p / WIDTH) as i32 + 1 - HEIGHT as i32;
            if dx * dx + dy * dy <= 24 * 24 {
                255
            } else {
                0
            }
        })
        .collect()
}

fn stroke(start_ms: u64, end_ms: u64, anchor_ms: u64) -> TemporalStroke {
    TemporalStroke {
        id: STROKE,
        start_ms,
        end_ms,
        mode: TemporalMode::Freeze { anchor_ms },
        points: vec![BrushPoint { x: 0.5, y: 0.5 }],
        radius: 0.125,
        feather: 0.0,
        strength: 1.0,
    }
}

fn proof_for_reimport(
    tools: &MediaTools,
    movie: &Path,
    save_as: &Path,
    fps: u32,
    first: usize,
    end: usize,
    donor: usize,
    mask: &[u8],
    explicit_sar: bool,
) -> Result<()> {
    let media = tools.probe(movie)?;
    assert_eq!(media.duration_ms, 1_500);
    assert!(media.has_audio);
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (WIDTH as u32, HEIGHT as u32, fps);
    let clip = t.append_video(media)?;
    // These are now origin-zero positions in the newly imported MP4.
    t.set_temporal_strokes(clip, vec![stroke(251, 750, 227)])?;
    t.save(save_as)?;
    let movie_bytes = fs::read(movie)?;
    let project_bytes = fs::read(save_as)?;
    let t = Timeline::load(save_as)?;
    let snapshot = serde_json::to_vec(&t)?;
    let observed = prepare_temporal_freeze_coverage(
        tools,
        &t,
        clip,
        STROKE,
        first as u64,
        &AtomicBool::new(false),
    );
    if explicit_sar {
        let proof = observed?;
        proof.revalidate_source()?;
        let f = proof.frame();
        assert_eq!(
            (f.width, f.height, f.fps),
            (WIDTH as u32, HEIGHT as u32, fps)
        );
        assert_eq!((f.clip_id, f.stroke_id), (clip, STROKE));
        assert_eq!(
            (f.program_frame, f.current_local, f.program_frames),
            (first as u64, first as u64, u64::from(fps) * 3 / 2)
        );
        assert_eq!(f.active_local, Some((first as u64, end as u64)));
        assert_eq!(f.donor_local, Some(donor as u64));
        assert_eq!(f.alpha, mask);
        assert_eq!(
            f.weighted_pixels as usize,
            mask.iter().filter(|&&alpha| alpha != 0).count()
        );
    } else {
        let error = observed.unwrap_err();
        assert!(format!("{error:#}").contains("SAR 1:1"), "{error:#}");
    }
    assert_eq!(serde_json::to_vec(&t)?, snapshot);
    assert_eq!(fs::read(save_as)?, project_bytes);
    assert_eq!(fs::read(movie)?, movie_bytes);
    Ok(())
}

fn export(tools: &MediaTools, timeline: &Timeline, output: &Path) -> Result<()> {
    let mut settings = ExportSettings::from_timeline(timeline);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, timeline, output, &settings, |_| {})
}

#[test]
fn first_active_stock_freeze_mp4_returns_to_existing_strict_coverage() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().canonicalize()?;
    let mask = hard_mask();
    for (fps, first, end, donor) in [(24, 7, 18, 5), (60, 16, 45, 13), (120, 31, 90, 27)] {
        let original = dir.join(format!("Native-{fps}.mov"));
        let authored = authored_video(fps);
        make_original(&tools, &original, fps, &authored)?;
        video_clock(&tools, &original, fps, fps as usize * 2, true)?;
        assert_eq!(decode_yuv(&tools, &original, fps as usize * 2)?, authored);
        let count = fps as usize * 3 / 2;
        let offset = fps as usize / 4;
        let media = tools.probe(&original)?;
        assert!(media.has_audio);
        assert_eq!(media.duration_ms, 2_000);
        let mut dry = Timeline::default();
        (dry.base.width, dry.base.height, dry.base.fps) = (WIDTH as u32, HEIGHT as u32, fps);
        let clip = dry.append_video(media.clone())?;
        dry.trim_video(0, 250, 1_750)?;
        let mut active = dry.clone();
        let authored_mark = stroke(501, 1000, 477);
        active.set_temporal_strokes(clip, vec![authored_mark.clone()])?;
        let saved = dir.join(format!("Author-{fps}.kadrs"));
        active.save(&saved)?;
        let active = Timeline::load(&saved)?;
        let dry_file = dir.join(format!("Dry-{fps}.mp4"));
        let active_file = dir.join(format!("Active-{fps}.mp4"));
        export(&tools, &dry, &dry_file)?;
        export(&tools, &active, &active_file)?;
        for (file, label) in [(&dry_file, "Dry"), (&active_file, "Active")] {
            video_clock(&tools, file, fps, count, true)?;
            check_sps(&tools, file, true)?;
            check_optional_mp4_pasp(file, true)?;
            proof_for_reimport(
                &tools,
                file,
                &dir.join(format!("Reopened-{label}-{fps}.kadrs")),
                fps,
                first,
                end,
                donor,
                &mask,
                true,
            )?;
        }

        let dry_pixels = decode_yuv(&tools, &dry_file, count)?;
        let actual = decode_yuv(&tools, &active_file, count)?;
        assert_eq!(
            dry_pixels.as_slice(),
            &authored[offset * FRAME..(offset + count) * FRAME]
        );
        let donor_source = &authored[(offset + donor) * FRAME..(offset + donor + 1) * FRAME];
        let mut changed_y = 0;
        for (k, frame) in actual.chunks_exact(FRAME).enumerate() {
            let current = &dry_pixels[k * FRAME..(k + 1) * FRAME];
            assert_eq!(
                (rails(frame, 10), rails(frame, 83)),
                (offset + k, 255 - offset - k)
            );
            if !(first..end).contains(&k) {
                assert_eq!(frame, current, "time exterior {fps}p #{k}");
                continue;
            }
            for (p, &weight) in mask.iter().enumerate() {
                let wanted = if weight == 0 {
                    current[p]
                } else {
                    donor_source[p]
                };
                assert_eq!(frame[p], wanted, "{fps}p #{k}, Y pixel {p}");
                changed_y += usize::from(frame[p] != current[p]);
            }
            for uv in [Y, Y + UV] {
                // Check fully covered 4:2:0 interior and distant exterior,
                // not subsampling-kernel values on the radius transition.
                let middle = uv + HEIGHT / 4 * (WIDTH / 2) + WIDTH / 4;
                assert_eq!(
                    frame[middle], donor_source[middle],
                    "{fps}p #{k}, UV interior"
                );
                assert_eq!(frame[uv], current[uv], "{fps}p #{k}, distant UV exterior");
            }
        }
        assert!(
            changed_y > (end - first) * 100,
            "the encoded first Freeze isn't dry"
        );
        assert_eq!(
            digest_audio(&tools, &active_file)?,
            digest_audio(&tools, &dry_file)?
        );

        if fps == 24 {
            // Hermetic old-signal control: make a real encoded MP4 with the
            // actual active pictures and all four colour tags, but no SAR.
            // Independent archived #27 output is tested separately; this
            // local reencode is not presented as that historical file.
            let retired_shape = dir.join("Retired missing-SAR control.mp4");
            let mut c = ffmpeg(&tools);
            raw_input(&mut c, fps)
                .arg("-i")
                .arg(&active_file)
                .args(["-map", "0:v:0", "-map", "1:a:0", "-vf", COLOUR]);
            encode_reference(&mut c)
                .args(["-c:a", "copy"])
                .arg(&retired_shape);
            with_input(&mut c, &actual)?;
            video_clock(&tools, &retired_shape, fps, count, false)?;
            check_sps(&tools, &retired_shape, false)?;
            check_optional_mp4_pasp(&retired_shape, false)?;
            assert_eq!(decode_yuv(&tools, &retired_shape, count)?, actual);
            proof_for_reimport(
                &tools,
                &retired_shape,
                &dir.join("Retired still refused.kadrs"),
                fps,
                first,
                end,
                donor,
                &mask,
                false,
            )?;

            // The authorized first-v1 signal transport may cover a following
            // adjacent dry placement from the exact same original.
            let mut two = dry.clone();
            two.trim_video(0, 250, 1_250)?;
            two.append_video(media)?;
            two.trim_video(1, 1_250, 1_750)?;
            two.set_temporal_strokes(clip, vec![authored_mark])?;
            let output = dir.join("First active then dry same-original.mp4");
            export(&tools, &two, &output)?;
            video_clock(&tools, &output, fps, count, true)?;
            check_sps(&tools, &output, true)?;
            check_optional_mp4_pasp(&output, true)?;
            assert_eq!(decode_yuv(&tools, &output, count)?, actual);
            proof_for_reimport(
                &tools,
                &output,
                &dir.join("Reopened two-placement output.kadrs"),
                fps,
                first,
                end,
                donor,
                &mask,
                true,
            )?;
        }
    }
    Ok(())
}
