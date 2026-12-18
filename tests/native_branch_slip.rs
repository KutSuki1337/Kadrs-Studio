//! Independent physical 24/60/120 Linux Branch Native Slip witness.
//! No expected placement, source id, AAC sample slice, or byte inventory
//! comes from the branch/precision plan or composer.
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_native_slip::{NativeSlipChoice, NativeSlipReview},
    branches_native_slip_source::verify_native_branch_slip_source,
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    native_v1::{NativeClip, NativeV1},
    precision_edit::{plan_native, Operation},
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};
const W: usize = 192;
const H: usize = 108;
const LEN: usize = W * H * 3 / 2;
const S: usize = 48000;
const TOTAL: usize = 120000;
const A_START: usize = 123 * 48;
const A_IN: usize = 137 * 48;
const A_OUT: usize = 2400 * 48;
const A_END: usize = A_START + A_OUT - A_IN;
const GAIN: f32 = 0.73;

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let r = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        r.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&r.stderr)
    );
    Ok(r.stdout)
}
fn ff(t: &MediaTools) -> Command {
    let mut c = Command::new(t.ffmpeg());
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
fn probe(t: &MediaTools, path: &Path, opts: &[&str]) -> Result<Value> {
    Ok(serde_json::from_slice(&run(Command::new(
        t.ffmpeg().with_file_name("ffprobe"),
    )
    .args(["-v", "error"])
    .args(opts)
    .args(["-of", "json"])
    .arg(path))?)?)
}
fn number(v: &Value) -> Result<u64> {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .with_context(|| format!("expected tick integer {v}"))
}
fn wave_point(i: usize) -> [i16; 2] {
    let x = i as f64 / S as f64;
    let s = |t: f64| (t * std::f64::consts::TAU).sin();
    let ch0 = 0.15 * s(367. * x + 49. * x * x) + 0.063 * s(1253. * x + 0.017 * s(4.8 * x));
    let ch1 = 0.16 * s(559. * x + 71. * x * x) + 0.047 * s(1759. * x + 0.016 * s(3.7 * x));
    [(ch0 * 32767.).round() as i16, (ch1 * 32767.).round() as i16]
}
fn make_wav(p: &Path) -> Result<()> {
    let bytes = 3 * S * 4;
    let mut d = b"RIFF".to_vec();
    d.extend(((36 + bytes) as u32).to_le_bytes());
    d.extend(b"WAVEfmt ");
    for v in [16u32] {
        d.extend(v.to_le_bytes());
    }
    for v in [1u16, 2] {
        d.extend(v.to_le_bytes());
    }
    for v in [S as u32, 4 * S as u32] {
        d.extend(v.to_le_bytes());
    }
    for v in [4u16, 16] {
        d.extend(v.to_le_bytes());
    }
    d.extend(b"data");
    d.extend((bytes as u32).to_le_bytes());
    for i in 0..3 * S {
        for v in wave_point(i) {
            d.extend(v.to_le_bytes());
        }
    }
    fs::write(p, d)?;
    Ok(())
}
fn make_silent(t: &MediaTools, p: &Path, fps: usize, role: usize) -> Result<()> {
    // Physical 15-bit ID row: guard and high bits distinguish all three
    // screen roles, actual N gets read independently from the coded pixels.
    let prefix = 512 * role;
    let filter=format!(
        "nullsrc=s={W}x{H}:r={fps}:d=2,geq=lum='if(between(Y,10,39),if(lt(X,12),222,if(gte(X,168),29,29+193*mod(floor((N+{prefix})/pow(2,floor(X/12)-1)),2))),if(lt(abs(X-mod(3*N+{x},W)),16),189,clip({l}+mod(floor(X/6)*2+floor(Y/8)*4+N*3,47),22,216)))':cb={u}:cr={v}",
        x=role*27,l=49+20*role,u=91+role*25,v=160-role*18
    );
    run(ff(t).args([
        "-f","lavfi","-i",&filter,"-map","0:v:0","-an","-vf",
        "setsar=1,format=yuv420p,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-c:v","libx264","-pix_fmt","yuv420p","-preset","veryfast","-crf","11","-bf","2","-g",&fps.to_string(),
        "-threads:v","1","-enc_time_base:v",&format!("1:{fps}"),"-video_track_timescale","120000",
        "-movie_timescale","48000","-movflags","+write_colr+faststart",
    ]).arg(p))?;
    let meta=probe(t,p,&["-show_frames","-show_streams","-show_entries",
        "stream=codec_type,time_base,duration_ts,avg_frame_rate,start_pts:frame=pts,duration,pict_type"])?;
    let streams = meta["streams"].as_array().context("source streams")?;
    let frames = meta["frames"].as_array().context("source frames")?;
    let dt = (120000 / fps) as u64;
    ensure!(
        streams.len() == 1
            && streams[0]["codec_type"] == "video"
            && streams[0]["time_base"] == "1/120000"
            && number(&streams[0]["start_pts"])? == 0
            && number(&streams[0]["duration_ts"])? == 240000
            && streams[0]["avg_frame_rate"] == format!("{fps}/1")
    );
    ensure!(frames.len() == 2 * fps && frames.iter().any(|fr| fr["pict_type"] == "B"));
    for (n, frame) in frames.iter().enumerate() {
        ensure!(number(&frame["pts"])? == n as u64 * dt && number(&frame["duration"])? == dt);
    }
    let y = raw(t, p)?;
    ensure!(y.len() == LEN * fps * 2);
    for (n, row) in y.chunks_exact(LEN).enumerate() {
        ensure!(
            id(row) == Some(prefix + n),
            "incorrect original silent source id {role}/{n}"
        );
    }
    Ok(())
}
fn raw(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    run(ff(t).arg("-i").arg(p).args([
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
        "rawvideo",
        "pipe:1",
    ]))
}
fn id(raw: &[u8]) -> Option<usize> {
    let read = |n: usize| raw[25 * W + 12 * n + 6] > 131;
    if !read(0) && raw[..W * H].iter().all(|&x| x <= 17) {
        return None;
    }
    assert!(read(0) && !read(14));
    Some((1..14).fold(0, |a, k| a + (usize::from(read(k)) << (k - 1))))
}
fn audio(t: &MediaTools, p: &Path, copy: bool) -> Result<Vec<u8>> {
    let mut c = ff(t);
    c.arg("-i").arg(p).args(["-map", "0:a:0", "-vn"]);
    if copy {
        c.args(["-c:a", "copy", "-f", "adts"]);
    } else {
        c.args(["-c:a", "pcm_f32le", "-f", "f32le"]);
    }
    run(c.arg("pipe:1"))
}
fn clock(t: &MediaTools, p: &Path, fps: usize) -> Result<(Value, Value)> {
    let v=probe(t,p,&["-select_streams","v:0","-show_frames","-show_streams","-show_entries",
        "stream=width,height,avg_frame_rate,time_base,duration_ts,nb_frames:frame=pts,best_effort_timestamp,duration"])?;
    let a = probe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_streams",
            "-show_entries",
            "stream=time_base,duration_ts,sample_rate,channels:packet=pts,dts,duration,size",
        ],
    )?;
    let sv = &v["streams"][0];
    let sa = &a["streams"][0];
    let frames = v["frames"].as_array().context("video clock list")?;
    let (tn, td) = sv["time_base"]
        .as_str()
        .context("video timebase")?
        .split_once('/')
        .context("video timebase ratio")?;
    let (tn, td): (u64, u64) = (tn.parse()?, td.parse()?);
    ensure!(
        num(&sv["width"])? == W
            && num(&sv["height"])? == H
            && sv["avg_frame_rate"] == format!("{fps}/1")
    );
    ensure!(frames.len() == 5 * fps / 2 && num(&sv["nb_frames"])? == 5 * fps / 2);
    ensure!(2 * number(&sv["duration_ts"])? * tn == 5 * td);
    for (i, f) in frames.iter().enumerate() {
        ensure!(
            tn * number(&f["pts"])? * fps as u64 == i as u64 * td
                && f["pts"] == f["best_effort_timestamp"]
        );
    }
    ensure!(
        sa["time_base"] == "1/48000"
            && sa["sample_rate"] == "48000"
            && sa["channels"] == 2
            && num(&sa["duration_ts"])? == TOTAL
    );
    Ok((v, a))
}
fn num(v: &Value) -> Result<usize> {
    Ok(usize::try_from(number(v)?)?)
}
fn make(t: &MediaTools, d: &Path, fps: usize) -> Result<(Timeline, u64, Vec<PathBuf>)> {
    let mut p = Timeline::default();
    p.base.width = W as u32;
    p.base.height = H as u32;
    p.base.fps = fps as u32;
    let mut paths = vec![];
    let mut ids = vec![];
    for k in 0..3 {
        let v = d.join(format!("real silent {k} {fps}.mp4"));
        make_silent(t, &v, fps, k)?;
        ids.push(p.append_video(t.probe(&v)?)?);
        paths.push(v);
    }
    let a = d.join("independent beacon stereo.wav");
    make_wav(&a)?;
    let (path, duration) = t.probe_audio(&a)?;
    let id = p.fresh_id()?;
    p.audio.push(AudioClip {
        id,
        path,
        source_duration_ms: duration,
        in_ms: (A_IN / 48) as u64,
        out_ms: (A_OUT / 48) as u64,
        start_ms: (A_START / 48) as u64,
        gain: GAIN,
        track: 0,
    });
    paths.push(a);
    let by = |id, gap, source_in, source_out| NativeClip {
        id,
        gap: gap as u64,
        source_in: source_in as u64,
        source_out: source_out as u64,
    };
    let n = NativeV1 {
        fps: fps as u32,
        clips: vec![
            by(ids[0], 0, fps / 4, 3 * fps / 4),
            by(ids[1], fps / 4, fps / 2 + 1, 3 * fps / 2 + 1),
            by(ids[2], fps / 4, fps, 3 * fps / 2),
        ],
    };
    p.native_v1 = Some(n.clone());
    n.apply_projection(&mut p)?;
    p.validate()?;
    Ok((p, ids[1], paths))
}
fn slip(p: &Timeline, id: u64, d: i64) -> Result<Timeline> {
    Ok(plan_native(p, id, Operation::Slip, d, false)?
        .context("nonzero fixture slip")?
        .timeline)
}
fn durable(t: &Timeline) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(t)?)
}
fn inventory(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut m = BTreeMap::new();
    for f in fs::read_dir(dir)? {
        let f = f?;
        ensure!(
            f.file_type()?.is_file(),
            "unexpected branch side file {}",
            f.path().display()
        );
        m.insert(
            f.file_name().to_string_lossy().into_owned(),
            fs::read(f.path())?,
        );
    }
    Ok(m)
}
fn saved(p: &Path, files: &[PathBuf]) -> Result<Vec<Vec<u8>>> {
    files
        .iter()
        .chain(std::iter::once(&p.to_path_buf()))
        .map(|p| Ok(fs::read(p)?))
        .collect()
}
fn compare_ids(data: &[u8], fps: usize, delta: isize) -> Result<()> {
    ensure!(data.len() == LEN * 5 * fps / 2);
    for (i, frame) in data.chunks_exact(LEN).enumerate() {
        let want = match i {
            _ if i < fps / 2 => Some(fps / 4 + i),
            _ if (3 * fps / 4..7 * fps / 4).contains(&i) => Some(
                (512 + i - 3 * fps / 4 + fps / 2 + 1)
                    .checked_add_signed(delta)
                    .unwrap(),
            ),
            _ if i >= 2 * fps => Some(1024 + fps + i - 2 * fps),
            _ => None,
        };
        ensure!(
            id(frame) == want,
            "f{fps} Program#{i}, observed {:?}, expected {want:?}",
            id(frame)
        );
    }
    Ok(())
}
fn waveform(bytes: &[u8], fps: usize) -> Result<f64> {
    let pcm: Vec<_> = bytes
        .chunks_exact(4)
        .map(|v| f32::from_le_bytes(v.try_into().unwrap()))
        .collect();
    ensure!((TOTAL..TOTAL + 1024).contains(&(pcm.len() / 2)));
    ensure!(pcm[..2 * (A_START - 2048)]
        .iter()
        .chain(pcm[2 * (A_END + 2048)..2 * TOTAL].iter())
        .all(|x| x.abs() < 0.008));
    let n = S / fps;
    let mut worst = 0f64;
    for frame in [
        fps / 2,
        3 * fps / 4,
        3 * fps / 4 + 1,
        7 * fps / 4 - 1,
        2 * fps,
    ] {
        let start = frame * n;
        let stop = start + n;
        ensure!(stop - start == n, "incorrect native audio sample interval");
        let score = |lag: isize| {
            let mut q = 0.;
            for i in start..stop {
                let pair = wave_point((i - A_START + A_IN).checked_add_signed(lag).unwrap());
                for c in 0..2 {
                    let value = pair[c] as f32 / 32768.0 * GAIN;
                    q += f64::from((pcm[2 * i + c] - value).powi(2));
                }
            }
            (q / (2 * n) as f64).sqrt()
        };
        let z = score(0);
        let min = (-5..=5)
            .min_by(|&x, &y| score(x).total_cmp(&score(y)))
            .unwrap();
        ensure!(z<0.012 && min.abs()<=1, "PCM timing error {fps}p Program {frame} sample [{start},{stop}), RMSE {z}, optimal lag {min}");
        worst = worst.max(z);
    }
    Ok(worst)
}

#[test]
fn exact_related_slips_keep_refuse_checkpoint_and_render_24_60_120() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    for fps in [24, 60, 120] {
        let d = temp.path().join(fps.to_string());
        fs::create_dir(&d)?;
        let (root, clip, mut sources) = make(&tools, &d, fps)?;
        let p = d.join("Original - Orbit Index.kadrs");
        root.save(&p)?;
        let store = BranchStore::for_project(&p)?;
        let parent = store.snapshot("Original physical root", &root)?;
        let current = slip(&root, clip, 1)?;
        let incoming = slip(&root, clip, -2)?;
        let i = store.snapshot_native_slip_child(
            "Incoming raw shift -2",
            &incoming,
            parent.id,
            clip,
        )?;
        current.save(&p)?;
        let c =
            store.snapshot_native_slip_child("Current raw shift +1", &current, parent.id, clip)?;
        ensure!(
            store.load(c.id)?.0.parent == Some(parent.id)
                && store.load(i.id)?.0.parent == Some(parent.id)
        );
        ensure!(
            durable(&store.load(c.id)?.1)? == durable(&current)?
                && durable(&store.load(i.id)?.1)? == durable(&incoming)?
        );
        let before = inventory(store.directory())?;
        ensure!(before.len() == 3);
        let original = saved(&p, &sources)?;
        ensure!(store
            .snapshot_child(
                "ordinary look-only path cannot apply Slip",
                &current,
                parent.id
            )
            .is_err());
        ensure!(store
            .prepare_native_slip_sibling(c.id, i.id, &root, clip)
            .is_err());
        ensure!(store
            .prepare_native_slip_sibling(c.id, i.id, &current, 1)
            .is_err());
        ensure!(store
            .prepare_native_slip_sibling(c.id, c.id, &current, clip)
            .is_err());
        let prepared = store.prepare_native_slip_sibling(c.id, i.id, &current, clip)?;
        ensure!(prepared.review().conflict());
        let witness =
            verify_native_branch_slip_source(&tools, prepared.review(), &AtomicBool::new(false))?;
        ensure!(store
            .commit_native_slip_sibling(&prepared, &current, None, &witness)
            .is_err());
        ensure!(store
            .commit_native_slip_sibling(
                &prepared,
                &current,
                Some(NativeSlipChoice::KeepCurrent),
                &witness
            )?
            .is_none());
        ensure!(inventory(store.directory())? == before && saved(&p, &sources)? == original);
        let changed_without_save = slip(&current, clip, 1)?;
        ensure!(store
            .commit_native_slip_sibling(
                &prepared,
                &changed_without_save,
                Some(NativeSlipChoice::TakeIncoming),
                &witness
            )
            .is_err());
        ensure!(inventory(store.directory())? == before && saved(&p, &sources)? == original);
        let applied = store
            .commit_native_slip_sibling(
                &prepared,
                &current,
                Some(NativeSlipChoice::TakeIncoming),
                &witness,
            )?
            .context("take must create one safety and actual candidate")?;
        let after = inventory(store.directory())?;
        ensure!(after.len() == 4 && before.iter().all(|(k, data)| after.get(k) == Some(data)));
        ensure!(
            saved(&p, &sources)? == original,
            "main saved file or original media changed before user Save"
        );
        ensure!(durable(&store.load(applied.safety_revision.id)?.1)? == durable(&current)?);
        ensure!(durable(&applied.timeline)? == durable(&incoming)?);
        ensure!(store
            .commit_native_slip_sibling(
                &prepared,
                &current,
                Some(NativeSlipChoice::TakeIncoming),
                &witness
            )
            .is_err());
        ensure!(inventory(store.directory())? == after);
        let a = d.join("Before real.mp4");
        let b = d.join("After real.mp4");
        let conf = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps: fps as u32,
            video_rate: VideoRate::Crf(0),
            audio_kbps: 192,
        };
        render_with_settings(&tools, &current, &a, &conf, |_| {})?;
        applied.timeline.save(&p)?;
        let reopen = Timeline::load(&p)?;
        ensure!(durable(&reopen)? == durable(&incoming)?);
        render_with_settings(&tools, &reopen, &b, &conf, |_| {})?;
        let before_raw = raw(&tools, &a)?;
        let after_raw = raw(&tools, &b)?;
        compare_ids(&before_raw, fps, 1)?;
        compare_ids(&after_raw, fps, -2)?;
        for (n, (x, y)) in before_raw
            .chunks_exact(LEN)
            .zip(after_raw.chunks_exact(LEN))
            .enumerate()
        {
            ensure!(
                (x != y) == (3 * fps / 4..7 * fps / 4).contains(&n),
                "exterior/color clock changed or actual target failed: {fps}p f#{n}"
            );
        }
        let audio_before = audio(&tools, &a, false)?;
        ensure!(
            audio_before == audio(&tools, &b, false)?
                && audio(&tools, &a, true)? == audio(&tools, &b, true)?
                && clock(&tools, &a, fps)? == clock(&tools, &b, fps)?
        );
        let rmse = waveform(&audio_before, fps)?;
        eprintln!("{fps}fps whole Program {} real IDs, changed only [{}..{}), real AAC/packet/PCM byte exact; sample intervals {} each, worst independently expected WAV-window RMS {:.5}", 5*fps/2,3*fps/4,7*fps/4,S/fps,rmse);
        for (file, bytes) in sources.iter().zip(&original) {
            ensure!(fs::read(file)? == *bytes);
        }
        if fps == 24 {
            // The authored children survive a failed byte-identical replacement,
            // even with same duration, metadata, and completely equal picture.
            current.save(&p)?;
            let aged = store.prepare_native_slip_sibling(c.id, i.id, &current, clip)?;
            let proof =
                verify_native_branch_slip_source(&tools, aged.review(), &AtomicBool::new(false))?;
            let child = store
                .directory()
                .join(format!("revision-{:04}.kbranch", i.id.get()));
            let anchored = fs::read(&child)?;
            let mut replaced = anchored.clone();
            replaced.push(b' ');
            // Same wire value after whitespace, different exact revision
            // bytes. Failure may not publish anything or rewrite a sibling.
            fs::write(&child, replaced)?;
            let perturbed = inventory(store.directory())?;
            let refused = store.commit_native_slip_sibling(
                &aged,
                &current,
                Some(NativeSlipChoice::TakeIncoming),
                &proof,
            );
            let still_perturbed = inventory(store.directory())?;
            fs::write(&child, anchored)?;
            ensure!(
                refused.is_err()
                    && perturbed == still_perturbed
                    && saved(&p, &sources)? == original
                    && inventory(store.directory())? == after
            );
            let again = store.prepare_native_slip_sibling(c.id, i.id, &current, clip)?;
            let won =
                verify_native_branch_slip_source(&tools, again.review(), &AtomicBool::new(false))?;
            let target = &sources[1];
            let displaced = d.join("withheld original inode.mp4");
            fs::rename(target, &displaced)?;
            fs::copy(&displaced, target)?;
            let gate = store.commit_native_slip_sibling(
                &again,
                &current,
                Some(NativeSlipChoice::TakeIncoming),
                &won,
            );
            fs::remove_file(target)?;
            fs::rename(&displaced, target)?;
            ensure!(
                gate.is_err()
                    && saved(&p, &sources)? == original
                    && inventory(store.directory())? == after
            );
        }
        sources.clear();
    }
    Ok(())
}

#[test]
fn authored_identical_current_and_invalid_neighbour_diffs_are_not_coerced() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let (base, id, _) = make(&tools, temp.path(), 24)?;
    let shifted = slip(&base, id, -2)?;
    let r = NativeSlipReview::new(&base, &base, &shifted, id)?;
    ensure!(!r.conflict());
    ensure!(r
        .stage(&base, Some(NativeSlipChoice::KeepCurrent))?
        .is_none());
    ensure!(r.stage(&base, None).is_err());
    ensure!(
        r.stage(&base, Some(NativeSlipChoice::TakeIncoming))?
            .as_ref()
            == Some(&shifted)
    );
    ensure!(NativeSlipReview::new(&base, &base, &base, id).is_err());
    ensure!(NativeSlipReview::new(&base, &base, &slip(&shifted, 1, 1)?, id).is_err());
    let mut zero = base.clone();
    zero.base.clips[0].volume = 0.0;
    let shifted_zero = slip(&zero, id, -2)?;
    let mut hidden = shifted_zero.clone();
    hidden.base.clips[0].volume = -0.0;
    ensure!(hidden == shifted_zero);
    ensure!(NativeSlipReview::validate_child(&zero, &hidden, id).is_err());
    Ok(())
}
