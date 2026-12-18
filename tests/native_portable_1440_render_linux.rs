//! Independent end-to-end video/audio readback for the internal 1440p120
//! QA milestone. Full raster sequences are never materialized by the test.
#![cfg(target_os = "linux")]

#[path = "support/native_portable_1440_fixture.rs"]
mod fixture;
#[path = "support/native_portable_1440_state.rs"]
mod state;

use anyhow::{bail, ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    env, fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
};

const CASE: &str = "native_portable_1440p120_pcm_and_vbr";
const AUDIO_CASES: [(usize, usize); 2] = [(20_841, 1200), (43_337, 1536)];
const CAPTURE_SCRIPT: &str = r#"#!/usr/bin/env python3
from pathlib import Path
import os, re, subprocess, sys
a=sys.argv[1:]
ff=os.environ['KADRS80_REAL_FF']
root=Path(os.environ['KADRS80_TAP_ROOT']).resolve(strict=True)
if len(a)>1 and a[-1].endswith('.mp4') and '[audio]' in a:
    matches=[i+1 for i,t in enumerate(a[:-1])
            if t in ('-/filter_complex','-filter_complex_script') and a[i+1]=='compose.graph']
    if matches:
        assert len(matches)==1
        pending=Path(a[-1])
        stage=pending.parent.resolve(strict=True)
        dest=stage.parent
        assert stage==Path.cwd().resolve() and stage.name.startswith('.kadrs-compose-')
        assert dest.parent==root and dest.name in ('before','slipped','reopened','untapped')
        if dest.name!='untapped':
            i=matches[0]
            m=[n+1 for n,t in enumerate(a[:-1]) if t=='-map' and a[n+1]=='[audio]']
            assert len(m)==1
            base=stage/'compose.graph'
            assert 0<base.stat().st_size<=262144
            graph=base.read_text(encoding='utf-8')
            slot=dest/'observed-stereo.f64'
            assert not slot.exists() and not slot.is_symlink()
            # Preserve the actual output command byte-for-byte, before
            # running any observation. Simultaneous fan-out can change
            # high-rate VBR scheduling, so its mux is not evidence here.
            subprocess.run([ff,*a],check=True)
            assert pending.is_file() and pending.stat().st_size>0
            lines=graph.split(';\n')
            table={}
            for n,line in enumerate(lines):
                match=re.search(r'\[([A-Za-z][A-Za-z0-9_]*)\]$',line)
                if match:
                    assert match[1] not in table
                    table[match[1]]=n
            need=['audio']
            chosen=set()
            while need:
                name=need.pop()
                n=table[name]
                if n in chosen: continue
                chosen.add(n)
                inputs=re.match(r'^(?:\[[^]]+\])*',lines[n])[0]
                for edge in re.findall(r'\[([^]]+)\]',inputs):
                    if edge in table: need.append(edge)
                    else: assert re.fullmatch(r'\d+:\d+',edge),edge
            audio=';\n'.join(lines[n] for n in sorted(chosen))
            assert 'amix=' in audio and 'alimiter=' in audio and 'scale=' not in audio
            observed=stage/'observe-only.graph'
            with observed.open('x',encoding='utf-8') as fp:
                fp.write(audio+';\n[audio]aformat=sample_fmts=fltp[qa_native_raw]')
            prefix=list(a[:i-1])
            if '-progress' in prefix:
                pos=prefix.index('-progress')
                del prefix[pos:pos+2]
            subprocess.run([ff,*prefix,a[i-1],str(observed),'-map','[qa_native_raw]',
                           '-c:a','pcm_f64le','-f','f64le',str(slot)],check=True)
            sys.exit(0)
os.execv(ff,[ff,*a])
"#;
static LIVE: AtomicBool = AtomicBool::new(false);

fn out(cmd: &mut Command) -> Result<Output> {
    let o = cmd.output().with_context(|| format!("{cmd:?}"))?;
    ensure!(
        o.status.success(),
        "{cmd:?}\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o)
}
fn ff(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args([
        "-hide_banner",
        "-v",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    c
}
fn probe_bin(tools: &MediaTools) -> Result<PathBuf> {
    let next = tools.ffmpeg().with_file_name("ffprobe");
    if next.is_file() {
        return Ok(fs::canonicalize(next)?);
    }
    let path = env::var_os("PATH").context("No PATH for FFprobe")?;
    env::split_paths(&path)
        .map(|p| p.join("ffprobe"))
        .find(|p| p.is_file())
        .context("No genuine FFprobe")
        .and_then(|p| Ok(fs::canonicalize(p)?))
}
fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let bytes = out(command(&probe_bin(tools)?)
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path))?
    .stdout;
    ensure!(bytes.len() <= 1024 * 1024, "Unexpected probe size");
    Ok(serde_json::from_slice(&bytes)?)
}
fn sha(path: &Path) -> Result<String> {
    let raw = out(Command::new("sha256sum").arg(path))?.stdout;
    Ok(String::from_utf8(raw)?
        .split_ascii_whitespace()
        .next()
        .context("missing SHA")?
        .to_owned())
}
fn it(x: &Value) -> Result<i64> {
    x.as_i64()
        .map(Ok)
        .unwrap_or_else(|| Ok(x.as_str().context("expected integer")?.parse()?))
}
fn rr(x: &Value) -> Result<(i64, i64)> {
    let (a, b) = x
        .as_str()
        .context("expected rational")?
        .split_once('/')
        .context("not rational")?;
    let (a, b): (i64, i64) = (a.parse()?, b.parse()?);
    ensure!(a > 0 && b > 0, "invalid rational");
    Ok((a, b))
}

fn ids(tools: &MediaTools, path: &Path, count: usize) -> Result<Vec<u16>> {
    // Crop before sending raw frames into the Rust process: just four rows
    // of Y from two well-separated redundant source barcode rails.
    let filters="[0:v:0]split[t][b];[t]crop=1792:2:384:128[top];[b]crop=1792:2:384:1312[bottom];[top][bottom]vstack=shortest=1,format=gray[rails]";
    let bytes = out(ff(tools)
        .args(["-filter_complex_threads", "1", "-threads", "1", "-i"])
        .arg(path)
        .args([
            "-filter_complex",
            filters,
            "-map",
            "[rails]",
            "-an",
            "-sn",
            "-dn",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]))?
    .stdout;
    const ROW: usize = 1792;
    ensure!(
        bytes.len() == count * 4 * ROW,
        "unexpected physical rail frame count"
    );
    let mut result = Vec::with_capacity(count);
    for (n, f) in bytes.chunks_exact(4 * ROW).enumerate() {
        let mut both = [0u16; 2];
        for (rail, dst) in both.iter_mut().enumerate() {
            let at = rail * 2 * ROW;
            let mut cells = [false; 28];
            for (i, d) in cells.iter_mut().enumerate() {
                let x = 32 + i * 64;
                let vals = [
                    f[at + x - 4],
                    f[at + x + 4],
                    f[at + ROW + x - 4],
                    f[at + ROW + x + 4],
                ];
                ensure!(
                    vals.iter().all(|&v| v >= 170) || vals.iter().all(|&v| v <= 88),
                    "ambiguous rail frame {n} rail {rail} cell {i}: {vals:?}"
                );
                *d = vals[0] >= 128;
            }
            ensure!(
                cells[0] && !cells[1] && !cells[26] && cells[27],
                "positional guard {n}"
            );
            for i in 0..12 {
                ensure!(cells[2 + i] != cells[14 + i], "missing complement {n}/{i}");
                *dst |= u16::from(cells[2 + i]) << i;
            }
        }
        ensure!(
            both[0] == both[1],
            "redundant physical rails disagree at {n}"
        );
        result.push(both[0]);
    }
    Ok(result)
}
fn video_clock(tools: &MediaTools, path: &Path, frames: usize) -> Result<(u64, f64, usize)> {
    let j=probe(tools,path,&["-select_streams","v:0","-show_streams","-show_packets","-show_entries",
        "stream=codec_name,width,height,field_order,pix_fmt,avg_frame_rate,r_frame_rate,time_base,start_pts,duration_ts:packet=pts,dts,duration,size"])?;
    let v = &j["streams"][0];
    ensure!(
        v["codec_name"] == "h264"
            && it(&v["width"])? == 2560
            && it(&v["height"])? == 1440
            && v["field_order"] == "progressive"
            && v["pix_fmt"] == "yuv420p",
        "wrong physical video signal {v:?}"
    );
    let tb = rr(&v["time_base"])?;
    for tag in ["avg_frame_rate", "r_frame_rate"] {
        let x = rr(&v[tag])?;
        ensure!(x.0 == 120 * x.1);
    }
    ensure!(
        it(&v["start_pts"])? == 0
            && i128::from(it(&v["duration_ts"])?) * i128::from(tb.0) * 120
                == frames as i128 * i128::from(tb.1),
        "bad stream time envelope"
    );
    let packets = j["packets"].as_array().context("no video packets")?;
    ensure!(packets.len() == frames);
    let mut pts = Vec::with_capacity(frames);
    let mut payload = 0u64;
    let mut last_dts = None;
    for x in packets {
        let (p, d, dur, b) = (
            it(&x["pts"])?,
            it(&x["dts"])?,
            it(&x["duration"])?,
            it(&x["size"])?,
        );
        ensure!(
            last_dts.is_none_or(|last| last < d) && b > 0 && dur * tb.0 * 120 == tb.1,
            "bad coded packet clock"
        );
        last_dts = Some(d);
        pts.push(p);
        payload += u64::try_from(b)?;
    }
    pts.sort_unstable();
    for (n, p) in pts.into_iter().enumerate() {
        ensure!(i128::from(p) * i128::from(tb.0) * 120 == n as i128 * i128::from(tb.1));
    }
    let decoded = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts,best_effort_timestamp,interlaced_frame,pict_type",
        ],
    )?;
    let pictured = decoded["frames"].as_array().context("no decoded frames")?;
    ensure!(pictured.len() == frames);
    let mut b = 0;
    for (n, x) in pictured.iter().enumerate() {
        let p = it(&x["pts"])?;
        ensure!(
            p == it(&x["best_effort_timestamp"])?
                && i128::from(p) * i128::from(tb.0) * 120 == n as i128 * i128::from(tb.1)
        );
        ensure!(it(&x["interlaced_frame"])? == 0);
        b += usize::from(x["pict_type"] == "B");
    }
    let kbps = payload as f64 * 8.0 / (frames as f64 / 120.0) / 1000.0;
    Ok((payload, kbps, b))
}

fn video_packet_hashes(tools: &MediaTools, path: &Path) -> Result<Vec<(i64, String)>> {
    let v = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_data_hash",
            "SHA256",
            "-show_entries",
            "packet=pts,data_hash",
        ],
    )?;
    let mut list = Vec::new();
    for x in v["packets"]
        .as_array()
        .context("missing video packet hashes")?
    {
        let hash = x["data_hash"].as_str().context("no video data SHA")?;
        ensure!(hash.len() == 71 && hash.starts_with("SHA256:"));
        list.push((it(&x["pts"])?, hash.to_owned()));
    }
    list.sort_unstable_by_key(|x| x.0);
    Ok(list)
}

fn audio_clock(tools: &MediaTools, path: &Path) -> Result<Value> {
    let j=probe(tools,path,&["-select_streams","a:0","-show_streams","-show_packets","-show_data_hash","SHA256",
        "-show_entries","stream=codec_name,profile,sample_rate,channels,channel_layout,time_base,start_pts,duration_ts:packet=pts,dts,duration,data_hash:packet_side_data=side_data_type,skip_samples,discard_padding"])?;
    let v = &j["streams"][0];
    ensure!(
        v["codec_name"] == "aac"
            && v["profile"] == "LC"
            && it(&v["sample_rate"])? == 48000
            && it(&v["channels"])? == 2
            && v["channel_layout"] == "stereo"
            && rr(&v["time_base"])? == (1, 48000)
            && it(&v["start_pts"])? == 0
            && it(&v["duration_ts"])? == 48000,
        "unexpected audio stream {v:?}"
    );
    let pa = j["packets"].as_array().context("AAC packets")?;
    ensure!((47..=49).contains(&pa.len()), "AAC packet count");
    let mut end = it(&pa[0]["pts"])?;
    ensure!(
        end == -1024
            && pa[0]["side_data_list"].as_array().is_some_and(|side| side
                .iter()
                .any(|entry| entry["side_data_type"] == "Skip Samples"
                    && it(&entry["skip_samples"]).ok() == Some(1024))),
        "no explicit AAC encoder-delay evidence"
    );
    for p in pa {
        let (pts, dts, dur) = (it(&p["pts"])?, it(&p["dts"])?, it(&p["duration"])?);
        ensure!(pts == end && dts == pts && (1..=1024).contains(&dur));
        ensure!(p["data_hash"]
            .as_str()
            .is_some_and(|x| x.starts_with("SHA256:") && x.len() == 71));
        end += dur;
    }
    ensure!(
        end == 48000,
        "packet presentation duration must match authored programme"
    );
    Ok(j)
}
fn pcm64(bytes: &[u8]) -> Result<Vec<[f64; 2]>> {
    ensure!(
        bytes.len() % 16 == 0 && bytes.len() <= 2 * 48000 * 16 + 32768,
        "unexpected PCM buffer"
    );
    Ok(bytes
        .chunks_exact(16)
        .map(|x| {
            [
                f64::from_le_bytes(x[..8].try_into().unwrap()),
                f64::from_le_bytes(x[8..].try_into().unwrap()),
            ]
        })
        .collect())
}
fn decode_audio(tools: &MediaTools, p: &Path) -> Result<Vec<[f64; 2]>> {
    pcm64(
        &out(ff(tools).args(["-threads", "1", "-i"]).arg(p).args([
            "-vn",
            "-map",
            "0:a:0",
            "-c:a",
            "pcm_f64le",
            "-f",
            "f64le",
            "pipe:1",
        ]))?
        .stdout,
    )
}
fn marker_from_spec(n: usize) -> [i16; 2] {
    let (t, window, levels, amplitudes, turns) = match n {
        28_041..=29_240 => (
            n - 28_041,
            300,
            [100, 85, 65, 95],
            [10_000, -5_300],
            [23, 37],
        ),
        50_537..=52_072 => (
            n - 50_537,
            384,
            [90, 60, 100, 80],
            [-4_100, 11_200],
            [31, 17],
        ),
        _ => return [0; 2],
    };
    [0, 1].map(|c| {
        let v = amplitudes[c] * levels[t / window] / 100;
        (if (t / turns[c]).is_multiple_of(2) {
            v
        } else {
            -v
        }) as i16
    })
}
fn reference(tools: &MediaTools, p: &Path) -> Result<Vec<[f64; 2]>> {
    let original = decode_audio(tools, p)?;
    ensure!(original.len() == 96000);
    for (n, &physical) in original.iter().enumerate() {
        ensure!(
            physical == marker_from_spec(n).map(|v| f64::from(v) / 32768.0),
            "source marker waveform differs at sample {n}"
        );
    }
    let mut target = vec![[0.0; 2]; 48000];
    for n in 2400..45600 {
        target[n] = original[n + 7200].map(|s| s * 0.75);
    }
    let mut count = 0;
    for (n, &[l, r]) in target.iter().enumerate() {
        let audible = AUDIO_CASES
            .iter()
            .any(|&(start, len)| (start..start + len).contains(&n));
        if audible {
            ensure!(l != 0.0 && r != 0.0 && l != r);
            count += 1;
        } else {
            ensure!(l == 0.0 && r == 0.0);
        }
    }
    ensure!(
        count == 2736 && 52 * 400 + 41 == AUDIO_CASES[0].0 && 108 * 400 + 137 == AUDIO_CASES[1].0
    );
    println!(
        "Exact physical rails use 400 A1 stereo pairs/frame: authored onsets {}, {}",
        AUDIO_CASES[0].0, AUDIO_CASES[1].0
    );
    Ok(target)
}
fn compare_decoded(actual: &[[f64; 2]], expected: &[[f64; 2]]) -> Result<()> {
    ensure!((48000..=49023).contains(&actual.len()));
    let mut distant_peak = 0.0f64;
    for (n, row) in actual[..48000].iter().enumerate() {
        ensure!(row.iter().all(|v| v.is_finite()));
        if !AUDIO_CASES
            .iter()
            .any(|&(s, m)| (s - 256..s + m + 256).contains(&n))
        {
            distant_peak = distant_peak.max(row[0].abs()).max(row[1].abs());
        }
    }
    ensure!(
        distant_peak <= 0.01,
        "Unexpected energy outside the preregistered ±256 guard: {distant_peak}"
    );
    for (start, count) in AUDIO_CASES {
        for c in 0..2 {
            let best = (-32_i32..=32)
                .map(|lag| {
                    let mut dot = 0.;
                    let mut u = 0.;
                    let mut v = 0.;
                    for n in start..start + count {
                        let a = expected[n][c];
                        let b = actual[(n as i32 + lag) as usize][c];
                        dot += a * b;
                        u += a * a;
                        v += b * b;
                    }
                    (dot / (u * v).sqrt(), lag)
                })
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .context("no correlation")?;
            ensure!(
                best.0 >= 0.93 && best.1.abs() <= 1,
                "AAC onsets diverge: {start} channel {c} {best:?}"
            );
            println!(
                "post-AAC marker n={start}, channel {c}: lag {} correlation {:.6}",
                best.1, best.0
            );
        }
    }
    println!(
        "Decoded programme {} physical pairs ({} after authored OUT); far-guard peak {:.8}",
        actual.len(),
        actual.len() - 48000,
        distant_peak
    );
    Ok(())
}
fn copy_seed(src: &Path, dst: &Path) -> Result<()> {
    let info = fs::metadata(src)?;
    ensure!(
        info.is_file() && (1..=256 * 1024 * 1024).contains(&info.len()),
        "fixture too large"
    );
    // Give this test its own inode: adding/removing a hard link would
    // change the shared QA original's ctime and stale another live proof.
    fs::copy(src, dst)?;
    Ok(())
}
fn full(root: &Path) -> Result<()> {
    let tools = MediaTools::discover()?;
    let names = ["before", "slipped", "reopened", "untapped"];
    for name in names {
        fs::create_dir(root.join(name))?;
    }
    let video = root.join("Оригинал 1440p Native 120.mp4");
    let wave = root.join("Оригинал A1 stereo.wav");
    if let Some(seed) = env::var_os("KADRS80_INPUT_FIXTURE") {
        let seed = PathBuf::from(seed);
        copy_seed(&seed.join("Original Native 120.mp4"), &video)?;
        copy_seed(&seed.join("Original A1 stereo.wav"), &wave)?;
    } else {
        fixture::make_video(&tools, &video, 120, 180)?;
        fixture::make_audio(&wave)?;
    }
    let orig_video_sha = sha(&video)?;
    let orig_wave_sha = sha(&wave)?;
    let input_expected: Vec<u16> = (0..180).collect();
    ensure!(ids(&tools, &video, 180)? == input_expected);
    let (bytes, rate, bframes) = video_clock(&tools, &video, 180)?;
    println!("Original true progressive H.264 2560×1440/120p: 180 ID/PTS, {bframes} B frames, {bytes} payload bytes, {rate:.3} decimal kbit/s");
    let expected = reference(&tools, &wave)?;
    let base = state::base(&tools, &video, &wave)?;
    let slip = state::slip(&base)?;
    let rendered = ExportSettings {
        video_rate: VideoRate::TargetKbps(100_000),
        ..ExportSettings::from_timeline(&base)
    };
    ensure!((rendered.width, rendered.height, rendered.fps) == (2560, 1440, 120));
    let legacy_save = root.join("Original v10.kadrs");
    let slip_save = root.join("Exact Slip.kadrs");
    base.save(&legacy_save)?;
    slip.save(&slip_save)?;
    let saved_paths = [sha(&legacy_save)?, sha(&slip_save)?];
    let write = |cut: &Timeline, stage: &str| -> Result<PathBuf> {
        let p = root.join(stage).join("Program 1440p120.mp4");
        compose::render_with_settings(&tools, cut, &p, &rendered, |_| {})?;
        Ok(p)
    };
    let before = write(&base, "before")?;
    let edited = write(&slip, "slipped")?;
    let untouched = write(&slip, "untapped")?;
    ensure!(
        !root.join("untapped").join("observed-stereo.f64").exists(),
        "untapped control unexpectedly captured"
    );
    let staging = root.join("Portable original name");
    let receipt = write_portable_copy(&slip, &staging, &LIVE)?;
    ensure!(receipt.assets == 2, "repeated V1 source must deduplicate");
    let fresh = root.join("Перемещённый Portable Native");
    fs::rename(staging, &fresh)?;
    let withdrawn = root.join("Originals genuinely unavailable");
    fs::create_dir(&withdrawn)?;
    let v_out = withdrawn.join(video.file_name().unwrap());
    let a_out = withdrawn.join(wave.file_name().unwrap());
    fs::rename(&video, &v_out)?;
    fs::rename(&wave, &a_out)?;
    ensure!(!video.exists() && !wave.exists() && tools.probe(&video).is_err());
    let reopened = Timeline::load(&verify_portable_copy(&fresh, &LIVE)?.project_file)?;
    let mut reduced = reopened.clone();
    for (m, o) in reduced.base.clips.iter_mut().zip(&slip.base.clips) {
        m.media.path = o.media.path.clone();
    }
    for (m, o) in reduced.audio.iter_mut().zip(&slip.audio) {
        m.path = o.path.clone();
    }
    ensure!(
        reduced == slip,
        "Portable changed authored values other than the two asset paths"
    );
    let relocated = write(&reopened, "reopened")?;
    ensure!([sha(&legacy_save)?, sha(&slip_save)?] == saved_paths);
    ensure!(sha(&v_out)? == orig_video_sha && sha(&a_out)? == orig_wave_sha);
    println!("Portable: two checked files ({} bytes), original locators withheld and relocated output SHA {}",
             receipt.bytes,sha(&relocated)?);
    let old_ids: Vec<u16> = (0..36).chain(60..108).chain(132..168).collect();
    let new_ids: Vec<u16> = (0..36).chain(61..109).chain(132..168).collect();
    let audio_packet = audio_clock(&tools, &before)?;
    let pre_aac_hash = sha(&root.join("before").join("observed-stereo.f64"))?;
    let baked_pcm = decode_audio(&tools, &before)?;
    compare_decoded(&baked_pcm, &expected)?;
    let edited_sha = sha(&edited)?;
    let edited_packets = video_packet_hashes(&tools, &edited)?;
    for (stage, p, want) in [
        ("before", &before, &old_ids),
        ("slipped", &edited, &new_ids),
        ("untapped", &untouched, &new_ids),
        ("reopened", &relocated, &new_ids),
    ] {
        let physical = ids(&tools, p, 120)?;
        ensure!(
            &physical == want,
            "physical source ordinal mismatch in {stage}: {physical:?}"
        );
        let (bytes, effective, bframes) = video_clock(&tools, p, 120)?;
        ensure!(effective.is_finite() && effective > 0.0);
        ensure!(
            audio_clock(&tools, p)? == audio_packet,
            "AAC payload or packet clock changed"
        );
        ensure!(decode_audio(&tools, p)? == baked_pcm, "decoded AAC changed");
        if stage != "untapped" {
            let capture = root.join(stage).join("observed-stereo.f64");
            ensure!(
                sha(&capture)? == pre_aac_hash,
                "replayed terminal master bytes changed"
            );
            let actual = pcm64(&fs::read(&capture)?)?;
            ensure!(actual.len() == 48000);
            for (n, (&a, &b)) in actual.iter().zip(&expected).enumerate() {
                ensure!(
                    a == b,
                    "pre-AAC mismatch at n={n}: actual {a:?}, expected {b:?} ({stage})"
                );
            }
        }
        let current_sha = sha(p)?;
        if matches!(stage, "untapped" | "reopened") {
            let packets = video_packet_hashes(&tools, p)?;
            ensure!(packets.len() == edited_packets.len());
            ensure!(packets.iter().zip(&edited_packets).all(|(a, b)| a.0 == b.0));
            let changed = packets
                .iter()
                .zip(&edited_packets)
                .filter(|(a, b)| a.1 != b.1)
                .count();
            println!("{stage} against earlier untouched Slip: full MP4 SHA equal={}, changed video packet payload hashes by PTS {changed}/{}",
                     current_sha==edited_sha,packets.len());
        }
        println!("{stage}: 120 physical IDs, coded/decode PTS, AAC sha/clock/PCM identical; requested VBR 100000 kbit/s, {bytes} actual coded video bytes/1.000s = {effective:.3} kbit/s ({bframes} B frames); MP4 SHA {current_sha}");
    }
    println!("48,000 exact signed pre-AAC stereo pairs in each of 3 actual graph replays; SHA {pre_aac_hash}");
    Ok(())
}

#[test]
#[ignore = "opt-in Linux physical QA: 1440p120 real x264 encode and decode, FFmpeg and Python 3 required"]
fn native_portable_1440p120_pcm_and_vbr() -> Result<()> {
    if let Some(root) = env::var_os("KADRS80_TAP_ROOT") {
        return full(Path::new(&root));
    }
    let tools = MediaTools::discover()?;
    let base = env::var_os("KADRS80_QA_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let hold = tempfile::Builder::new()
        .prefix("native-1440-physical-")
        .tempdir_in(&base)?;
    let root = hold.path().canonicalize()?;
    let bin = root.join("instrument");
    fs::create_dir(&bin)?;
    let ff = bin.join("ffmpeg");
    fs::write(&ff, CAPTURE_SCRIPT)?;
    fs::set_permissions(&ff, fs::Permissions::from_mode(0o700))?;
    symlink(probe_bin(&tools)?, bin.join("ffprobe"))?;
    let o = Command::new(env::current_exe()?)
        .args(["--ignored", "--exact", CASE, "--nocapture"])
        .env("FFMPEG_DIR", &bin)
        .env("KADRS80_REAL_FF", fs::canonicalize(tools.ffmpeg())?)
        .env("KADRS80_TAP_ROOT", &root)
        .output()
        .context("isolated renderer and tap test")?;
    print!("{}", String::from_utf8_lossy(&o.stdout));
    if !o.status.success() {
        bail!(
            "isolated exact renderer test: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    Ok(())
}
