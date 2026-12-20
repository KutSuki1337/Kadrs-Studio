//! Independent compatibility control for the existing AAC-LC HFR route.
//! No BranchStore path participates: this runs the actual saved v40 export.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_assets::sha256_hex,
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    hfr_pitch_audio::{HfrPitchAudio, HfrPitchAudioInput},
    media::MediaTools,
    retime::Retime,
    timeline::Timeline,
};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

const W: usize = 160;
const H: usize = 96;
const S: usize = 48_000;
const MARKS: [[usize; 2]; 3] = [[2_711, 2_748], [18_873, 18_926], [42_811, 42_840]];
const STATION: [f64; 2] = [1_260.0, 1_940.0];

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let output = cmd.output().with_context(|| format!("launch {cmd:?}"))?;
    ensure!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn ff(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    command
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    Ok(serde_json::from_slice(&run(Command::new(
        tools.ffmpeg().with_file_name("ffprobe"),
    )
    .args(["-v", "error"])
    .args(args)
    .args(["-of", "json", "-i"])
    .arg(path))?)?)
}

fn i(value: &Value) -> Result<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .with_context(|| format!("missing integer: {value}"))
}

fn authors_pcm(n: usize, channel: usize) -> i16 {
    use std::f64::consts::TAU;
    let mut sample = 0.0;
    if (7_000..16_000).contains(&n) {
        let blend = ((n - 7_000).min(16_000 - n) as f64 / 600.0).min(1.0);
        sample += (0.25 + 0.04 * channel as f64)
            * blend
            * (TAU * STATION[channel] * n as f64 / S as f64 + 0.31 * channel as f64).sin();
    }
    for (j, mark) in MARKS.iter().enumerate() {
        let x = (n as f64 - mark[channel] as f64) / (20.0 + j as f64 * 3.0);
        if x.abs() < 5.0 {
            sample += (0.54 - j as f64 * 0.04 + channel as f64 * 0.02)
                * (-x * x / 2.0).exp()
                * ((1.85 + 0.34 * j as f64) * x).cos();
        }
    }
    // Deliberately keep signal near real EOF; the codec service tail is
    // measured separately, never used to define when the Program stops.
    if n >= 46_400 {
        let x = (n - 46_400) as f64;
        let frequency = 537.0 + 157.0 * channel as f64;
        sample += 0.19 * (x / 230.0).min(1.0) * (TAU * frequency * x / S as f64 + 0.4).cos();
    }
    (sample * 32768.0).round() as i16
}

fn make(tools: &MediaTools, root: &Path, source: &Path, fps: usize) -> Result<()> {
    let authored = root.join("authored stereo.pcm");
    let bytes = (0..S)
        .flat_map(|n| (0..2).flat_map(move |ch| authors_pcm(n, ch).to_le_bytes()))
        .collect::<Vec<_>>();
    fs::write(&authored, bytes)?;
    // The full decoded image test compares active/muted hashes; its luma
    // rail separately reads the physical zero-based encoded frame index.
    let graph = format!("nullsrc=s={W}x{H}:r={fps}:d=1,geq=lum='if(between(Y,6,20),if(lt(X,12),224,if(gte(X,132),29,29+195*mod(floor(N/pow(2,floor(X/12)-1)),2))),64+mod(3*floor(N/7)+floor(X/12),62))':cb=103:cr=154,setsar=1,format=yuv420p");
    let rate = fps.to_string();
    let timebase = format!("1:{fps}");
    run(ff(tools)
        .args([
            "-f", "lavfi", "-i", &graph, "-f", "s16le", "-ar", "48000", "-ac", "2", "-i",
        ])
        .arg(authored)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "15",
            "-bf",
            "2",
            "-g",
            &rate,
            "-threads:v",
            "1",
            "-enc_time_base:v",
            &timebase,
            "-video_track_timescale",
            "720000",
            "-movie_timescale",
            "48000",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-movflags",
            "+faststart",
        ])
        .arg(source))?;
    Ok(())
}

fn picture(
    tools: &MediaTools,
    source: &Path,
    count: usize,
    scale: usize,
    fps: usize,
) -> Result<()> {
    let report = probe(
        tools,
        source,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,avg_frame_rate,duration_ts:frame=pts,best_effort_timestamp,duration",
        ],
    )?;
    let header = &report["streams"][0];
    let frames = report["frames"]
        .as_array()
        .context("missing physical video ledger")?;
    let step = (scale / fps) as i64;
    ensure!(
        header["time_base"] == format!("1/{scale}")
            && header["avg_frame_rate"] == format!("{fps}/1")
            && i(&header["duration_ts"])? == count as i64 * step
            && frames.len() == count
    );
    for (n, frame) in frames.iter().enumerate() {
        ensure!(
            i(&frame["pts"])? == n as i64 * step
                && frame["best_effort_timestamp"] == frame["pts"]
                && i(&frame["duration"])? == step,
            "wrong physical PTS at ordinal {n}"
        );
    }
    let rail = run(ff(tools).arg("-i").arg(source).args([
        "-map",
        "0:v:0",
        "-an",
        "-vf",
        "crop=160:2:0:10,format=gray",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    ensure!(rail.len() == count * W * 2);
    for (n, row) in rail.chunks_exact(W * 2).enumerate() {
        let bit = |b: usize| row[6 + 12 * b] > 127;
        let found: usize = (1..11).map(|b| usize::from(bit(b)) << (b - 1)).sum();
        ensure!(
            bit(0) && !bit(11) && found == n,
            "expected physical rail {n}, found {found}"
        );
    }
    Ok(())
}

fn image_hashes(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    run(ff(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-f",
        "framehash",
        "-hash",
        "sha256",
        "pipe:1",
    ]))
}

fn aac_ledger(tools: &MediaTools, path: &Path, logical: usize, is_mov: bool) -> Result<Value> {
    let report = probe(tools, path, &[
        "-select_streams", "a:0", "-show_format", "-show_streams", "-show_packets", "-show_entries",
        "stream=codec_name,profile,sample_rate,channels,channel_layout,time_base,start_pts,duration_ts:packet=pts,dts,duration:packet_side_data=side_data_type,skip_samples,discard_padding:format_tags=major_brand",
    ])?;
    if is_mov {
        ensure!(report["format"]["tags"]["major_brand"] == "qt  ");
    }
    let stream = &report["streams"][0];
    ensure!(
        stream["codec_name"] == "aac"
            && stream["profile"] == "LC"
            && stream["sample_rate"] == "48000"
            && stream["channels"] == 2
            && stream["channel_layout"] == "stereo"
            && stream["time_base"] == "1/48000"
            && i(&stream["start_pts"])? == 0
            && i(&stream["duration_ts"])? == logical as i64
    );
    let packets = report["packets"]
        .as_array()
        .context("missing physical AAC packet ledger")?;
    ensure!(packets.len() == logical.div_ceil(1024) + 1);
    for (n, packet) in packets.iter().enumerate() {
        let pts = (n as i64 - 1) * 1024;
        let duration = (logical as i64 - pts).min(1024);
        ensure!(
            i(&packet["pts"])? == pts
                && i(&packet["dts"])? == pts
                && i(&packet["duration"])? == duration
        );
        if n == 0 {
            let side = packet["side_data_list"]
                .as_array()
                .context("missing exact codec priming")?;
            ensure!(
                side.len() == 1
                    && side[0]["side_data_type"] == "Skip Samples"
                    && side[0]["skip_samples"] == 1024
                    && side[0]["discard_padding"] == 0
            );
        } else {
            ensure!(packet.get("side_data_list").is_none());
        }
    }
    Ok(report["packets"].clone())
}

struct Pcm(Vec<u8>);

impl Pcm {
    fn len(&self) -> usize {
        self.0.len() / 8
    }
    fn at(&self, n: usize, ch: usize) -> f64 {
        let p = n * 8 + ch * 4;
        f64::from(f32::from_le_bytes(self.0[p..p + 4].try_into().unwrap()))
    }
}

fn decode(tools: &MediaTools, path: &Path, raw: bool) -> Result<Pcm> {
    let bytes = run(ff(tools)
        .args(["-ignore_editlist", if raw { "1" } else { "0" }, "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]))?;
    ensure!(
        bytes.len() % 8 == 0
            && bytes
                .chunks_exact(4)
                .all(|s| f32::from_le_bytes(s.try_into().unwrap()).is_finite())
    );
    Ok(Pcm(bytes))
}

fn estimate_hz(audio: &Pcm, channel: usize, lo: usize, hi: usize) -> Result<f64> {
    let mut crossings = Vec::new();
    for k in lo..hi - 1 {
        let a = audio.at(k, channel);
        let b = audio.at(k + 1, channel);
        if a <= 0.0 && b > 0.0 {
            crossings.push(k as f64 - a / (b - a));
        }
    }
    ensure!(crossings.len() > 30, "pitched station is missing");
    Ok((crossings.len() - 1) as f64 * S as f64 / (crossings.last().unwrap() - crossings[0]))
}

fn physical_marker(
    reference: &Pcm,
    output: &Pcm,
    center: usize,
    channel: usize,
    fps: usize,
) -> Result<(i32, f64)> {
    // Linear resampling of physically read *source AAC* is an independent
    // local phase oracle, not the product's high-quality pitch kernel.
    let middle = ((center * fps + 30) / 60) as i32;
    let score = |lag| {
        let (mut xy, mut xx, mut yy) = (0.0, 0.0, 0.0);
        for p in (middle - 160)..=(middle + 160) {
            let t = f64::from(p) * 60.0 / fps as f64;
            let lo = t.floor() as usize;
            let a = reference.at(lo, channel);
            let b = reference.at(lo + 1, channel);
            let x = a + (t - lo as f64) * (b - a);
            let y = output.at((p + lag) as usize, channel);
            xy += x * y;
            xx += x * x;
            yy += y * y;
        }
        if xx < 0.3 || yy < 0.3 {
            0.0
        } else {
            xy / (xx * yy).sqrt()
        }
    };
    let (lag, correlation) = (-64_i32..=64)
        .map(|n| (n, score(n)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    ensure!(
        lag.abs() <= 12 && correlation > 0.95,
        "{fps} ch{channel} source#{center}: resampled marker lag {lag}, correlation {correlation}"
    );
    Ok((lag, correlation))
}

#[test]
fn legacy_quicktime_aac_hfr_still_conforms_real_picture_and_pitch() -> Result<()> {
    let tools = MediaTools::discover()?;
    for fps in [144_usize, 240] {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path();
        let source = dir.join("original QuickTime AAC.mov");
        make(&tools, dir, &source, fps)?;
        picture(&tools, &source, fps, 720_000, fps)?;
        aac_ledger(&tools, &source, S, true)?;
        let reference = decode(&tools, &source, false)?;
        let raw = decode(&tools, &source, true)?;
        ensure!(
            reference.len() == 48_128
                && raw.len() == 49_152
                && &raw.0[1_024 * 8..] == reference.0.as_slice()
        );
        let tail_peak = (S..reference.len())
            .map(|n| reference.at(n, 0).abs())
            .fold(0.0, f64::max);
        ensure!(
            tail_peak > 0.001,
            "fixture did not exercise a nonzero AAC service tail"
        );
        drop(raw);

        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (W as u32, H as u32, 60);
        let id = cut.append_video(tools.probe(&source)?)?;
        cut.set_primary_retime(
            id,
            Retime::Forward {
                speed: 60.0 / fps as f32,
            },
        )?;
        let mut muted = cut.clone();
        muted.base.clips[0].volume = 0.0;
        muted.validate()?;
        let binding = HfrPitchAudio {
            clip_id: id,
            source_rate: fps as u32,
            input: HfrPitchAudioInput::AacLc,
        };
        cut.set_hfr_pitch_audio(Some(binding.clone()))?;
        let project = dir.join("existing v40 shape.kadrs");
        cut.save(&project)?;
        let wire: Value = serde_json::from_slice(&fs::read(&project)?)?;
        ensure!(wire["version"] == 40);
        let reopened = Timeline::load(&project)?;
        ensure!(reopened.hfr_pitch_audio.as_ref() == Some(&binding));
        let settings = ExportSettings {
            video_rate: VideoRate::Crf(0),
            ..ExportSettings::from_timeline(&reopened)
        };
        let active = dir.join("audible native pitch.mp4");
        let silent = dir.join("unchanged mute.mp4");
        render_with_settings(&tools, &reopened, &active, &settings, |_| {})?;
        render_with_settings(&tools, &muted, &silent, &settings, |_| {})?;
        picture(&tools, &active, fps, 60, 60)?;
        picture(&tools, &silent, fps, 60, 60)?;
        let actual_frames = image_hashes(&tools, &active)?;
        ensure!(
            actual_frames == image_hashes(&tools, &silent)?,
            "hearing the clip changed its actual video"
        );
        let logical = fps * 800;
        ensure!(
            aac_ledger(&tools, &active, logical, false)?
                == aac_ledger(&tools, &silent, logical, false)?
        );
        let mute = decode(&tools, &silent, false)?;
        ensure!(
            mute.len() == logical.div_ceil(1024) * 1024
                && (0..mute.len()).all(|n| mute.at(n, 0) == 0.0 && mute.at(n, 1) == 0.0)
        );
        let mute_pcm_sha = sha256_hex(&mute.0);
        drop(mute);
        let observed = decode(&tools, &active, false)?;
        ensure!(observed.len() == logical.div_ceil(1024) * 1024);
        let mut worst_lag = 0_i32;
        let mut min_correlation = 1.0_f64;
        let mut worst_hz = 0.0_f64;
        for (channel, &source_hz) in STATION.iter().enumerate() {
            for mark in MARKS {
                let (lag, correlation) =
                    physical_marker(&reference, &observed, mark[channel], channel, fps)?;
                worst_lag = worst_lag.max(lag.abs());
                min_correlation = min_correlation.min(correlation);
            }
            let source_measured = estimate_hz(&reference, channel, 8_000, 15_000)?;
            let actual_hz = estimate_hz(&observed, channel, 8_000 * fps / 60, 15_000 * fps / 60)?;
            let expected = source_hz * 60.0 / fps as f64;
            ensure!((source_measured - source_hz).abs() < 0.75 && (actual_hz - expected).abs() < 0.75,
                "{fps} ch{channel} expected {expected:.5} Hz after conform, got {actual_hz:.5} (source {source_measured:.5})");
            worst_hz = worst_hz.max((actual_hz - expected).abs());
        }
        let total_disk = fs::read_dir(dir)?
            .try_fold(0_u64, |sum, entry| -> std::io::Result<u64> {
                Ok(sum + entry?.metadata()?.len())
            })?;
        ensure!(
            total_disk < 3 * 1024 * 1024,
            "legacy fixture no longer small: {total_disk} bytes"
        );
        eprintln!(
            "HFR-AAC-BYTES {fps} {} {} {} {} {}",
            sha256_hex(&fs::read(&active)?),
            sha256_hex(&fs::read(&silent)?),
            sha256_hex(&actual_frames),
            sha256_hex(&observed.0),
            mute_pcm_sha
        );
        eprintln!("QT/AAC {fps}→60: {fps} physical pictures; {logical} logical stereo pairs; original service tail peak {tail_peak:.7}; worst marker lag {worst_lag} pairs, min correlation {min_correlation:.6}, max tone error {worst_hz:.6} Hz; fixture {total_disk} B");
    }
    Ok(())
}
