//! Real A/V and immutable original-file evidence for named recovery.
//! Sources are small local originals generated here, no proprietary inputs.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    recovery::RecoveryStore,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    f64::consts::TAU,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

const W: usize = 112;
const H: usize = 64;
const FRAME: usize = W * H * 3 / 2;
const RATE: usize = 48_000;
const SAVED_IN: [usize; 2] = [250, 500];
const PRIOR_IN: [usize; 2] = [250, 750];
const RECOVERED_IN: [usize; 2] = [500, 750];
const SAVED_GAIN: [f32; 2] = [0.91, 0.88];
const PRIOR_GAIN: [f32; 2] = [0.91, 0.64];
const RECOVERED_GAIN: [f32; 2] = [0.76, 0.37];

fn run(cmd: &mut Command) -> Vec<u8> {
    let result = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        result.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = command(tools.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn probe(tools: &MediaTools, media: &Path, args: &[&str]) -> Value {
    let name = format!("ffprobe{}", std::env::consts::EXE_SUFFIX);
    let adjacent = tools.ffmpeg().with_file_name(&name);
    let mut cmd = if adjacent.is_file() {
        command(&adjacent)
    } else {
        command(Path::new(&name))
    };
    serde_json::from_slice(&run(cmd
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(media)))
    .unwrap()
}

fn integer(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .expect("ffprobe integer")
}

fn frequency(asset: usize, ch: usize) -> usize {
    [[457, 653], [787, 1151]][asset][ch]
}

fn amplitude(ch: usize) -> f64 {
    [0.145, 0.105][ch]
}

fn source(tools: &MediaTools, out: &Path, fps: u32, asset: usize) {
    // Nine source-ordinal bits and one independent source label bit. Note
    // that the selected source isn't inferred from the programme position.
    let label_base = asset * 512;
    let video = format!(
        "nullsrc=s={W}x{H}:r={fps}:d=2,geq=lum='if(lt(Y,12),if(lt(X,100),if(mod(floor((N+{label_base})/pow(2,floor(X/10))),2),180,44),84),{floor}+mod(N,31))':cb={cb}:cr={cr}",
        floor=66+asset*38, cb=115+asset*23, cr=163-asset*35,
    );
    let sine = format!(
        "aevalsrc={}*sin(2*PI*{}*t)|{}*sin(2*PI*{}*t):s={RATE}:d=2",
        amplitude(0),
        frequency(asset, 0),
        amplitude(1),
        frequency(asset, 1)
    );
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            &video,
            "-f",
            "lavfi",
            "-i",
            &sine,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "alac",
            "-sample_fmt",
            "s16p",
        ])
        .arg(out));
}

fn edit(base: &Timeline, offsets: [usize; 2], gains: [f32; 2]) -> Timeline {
    let mut result = base.clone();
    for (i, start) in offsets.into_iter().enumerate() {
        result
            .trim_video(i, start as u64, (start + 1000) as u64)
            .unwrap();
        result.base.clips[i].volume = gains[i];
    }
    result.validate().unwrap();
    assert_eq!(result.duration_ms(), 2000);
    result
}

struct Fixture {
    path: PathBuf,
    sidecar: PathBuf,
    movie_inputs: [PathBuf; 2],
    branches: PathBuf,
    saved: Timeline,
    prior: Timeline,
    pending: Timeline,
}

fn create_fixture(tools: &MediaTools, root: &Path, fps: u32) -> Result<Fixture> {
    fs::create_dir(root)?;
    let movie_inputs = ["Copper asset A.mp4", "Slate asset Б.mp4"].map(|p| root.join(p));
    let mut source_cut = Timeline::default();
    source_cut.base.width = W as u32;
    source_cut.base.height = H as u32;
    source_cut.base.fps = fps;
    for (i, path) in movie_inputs.iter().enumerate() {
        source(tools, path, fps, i);
        let media = tools.probe(path)?;
        assert!(media.has_audio && media.duration_ms == 2_000);
        source_cut.append_video(media)?;
    }
    let saved = edit(&source_cut, SAVED_IN, SAVED_GAIN);
    let prior = edit(&source_cut, PRIOR_IN, PRIOR_GAIN);
    let pending = edit(&source_cut, RECOVERED_IN, RECOVERED_GAIN);
    let path = root.join("Source project.kadrs");
    saved.save(&path)?;
    let branches = BranchStore::for_project(&path)?;
    let revision = branches.snapshot("Existing independent revision", &saved)?;
    assert_eq!(branches.load(revision.id)?.1, saved);
    Ok(Fixture {
        path,
        sidecar: root.join("Source project.kadrs.autosave"),
        movie_inputs,
        branches: branches.directory().to_path_buf(),
        saved,
        prior,
        pending,
    })
}

fn tree_bytes(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    if !root.exists() {
        return Vec::new();
    }
    let mut entries: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| (path.file_name().unwrap().into(), fs::read(&path).unwrap()))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn render(tools: &MediaTools, edit: &Timeline, out: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 384,
        ..ExportSettings::from_timeline(edit)
    };
    render_with_settings(tools, edit, out, &settings, |_| {})
}

fn frame_label(frame: &[u8]) -> usize {
    (0..10).fold(0, |bits, b| {
        bits | (usize::from(frame[7 * W + 5 + b * 10] >= 110) << b)
    })
}

fn video(tools: &MediaTools, out: &Path, fps: u32, starts: [usize; 2]) -> Vec<u8> {
    let doc = probe(
        tools,
        out,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=codec_name,time_base,start_pts,duration_ts:frame=best_effort_timestamp",
        ],
    );
    let stream = &doc["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["time_base"], format!("1/{fps}"));
    assert_eq!(integer(&stream["start_pts"]), 0);
    assert_eq!(integer(&stream["duration_ts"]), i64::from(2 * fps));
    let pts = doc["frames"].as_array().unwrap();
    assert_eq!(pts.len(), (2 * fps) as usize);
    for (i, frame) in pts.iter().enumerate() {
        assert_eq!(integer(&frame["best_effort_timestamp"]), i as i64);
    }
    let yuv = run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(out).args([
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
    ]));
    assert_eq!(yuv.len(), (2 * fps) as usize * FRAME);
    let fps = fps as usize;
    for (i, frame) in yuv.chunks_exact(FRAME).enumerate() {
        let source_id = i / fps;
        let expected = 512 * source_id + starts[source_id] * fps / 1000 + i % fps;
        assert_eq!(
            frame_label(frame),
            expected,
            "source label at programme f{i} ({fps}fps)"
        );
    }
    yuv
}

fn audio(tools: &MediaTools, out: &Path, starts: [usize; 2], gains: [f32; 2]) -> (Vec<u8>, f64) {
    let doc = probe(
        tools,
        out,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_entries",
            "stream=codec_name,time_base,start_pts,duration_ts,channels:packet=pts,duration",
        ],
    );
    let stream = &doc["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(stream["time_base"], "1/48000");
    assert_eq!(integer(&stream["start_pts"]), 0);
    assert_eq!(integer(&stream["duration_ts"]), (2 * RATE) as i64);
    assert_eq!(integer(&stream["channels"]), 2);
    let mut next = -1024;
    let packets = doc["packets"].as_array().unwrap();
    for packet in packets {
        assert_eq!(integer(&packet["pts"]), next);
        let len = integer(&packet["duration"]);
        assert!((1..=1024).contains(&len));
        next += len;
    }
    assert_eq!(next, (2 * RATE) as i64);
    let pcm = run(ffmpeg(tools).arg("-i").arg(out).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]));
    assert_eq!(pcm.len() % 4, 0);
    assert!((2 * RATE..2 * RATE + 1024).contains(&(pcm.len() / 4)));
    let mut residual = 0.0_f64;
    for (asset, in_point) in starts.into_iter().enumerate() {
        for ch in 0..2 {
            for (lo, hi) in [(4000, 11000), (16000, 24000), (34000, 43800)] {
                let mut expected2 = 0.0;
                let mut error2 = 0.0;
                let gain = f64::from(gains[asset]);
                for n in lo..hi {
                    let pos = 4 * (asset * RATE + n) + 2 * ch;
                    let real = f64::from(i16::from_le_bytes([pcm[pos], pcm[pos + 1]])) / 32768.0;
                    let t = (in_point * RATE / 1000 + n) as f64 / RATE as f64;
                    let want = gain * amplitude(ch) * (TAU * frequency(asset, ch) as f64 * t).sin();
                    expected2 += want.powi(2);
                    error2 += (real - want).powi(2);
                }
                let e = (error2 / expected2).sqrt();
                assert!(e < 0.029, "source identity/trim/gain or PCM phase changed: {asset} ch{ch} {lo}..{hi}: {e}");
                residual = residual.max(e);
            }
        }
    }
    (pcm, residual)
}

// Keep this independent of v2 names: both old and new exact runtimes can
// render the same authored/moved edits for cross-version receipt equality.
fn proved_render(
    tools: &MediaTools,
    edit: &Timeline,
    out: &Path,
    fps: u32,
    offsets: [usize; 2],
    gains: [f32; 2],
) -> Result<(Vec<u8>, Vec<u8>, f64)> {
    render(tools, edit, out)?;
    let (stereo, error) = audio(tools, out, offsets, gains);
    Ok((video(tools, out, fps, offsets), stereo, error))
}

#[test]
fn v2_candidate_preserves_disk_and_real_ab_differs_only_by_authored_timeline() -> Result<()> {
    use kadrs::recovery::RecoverySource;
    let scratch = tempfile::tempdir()?;
    let tools =
        MediaTools::discover().context("actual FFmpeg is required for recovery A/V proof")?;
    for fps in [24, 60, 120] {
        let f = create_fixture(&tools, &scratch.path().join(format!("{fps}-fps")), fps)?;
        let parent = f.path.parent().unwrap();
        let saved_disk = fs::read(&f.path)?;
        let original_media = f.movie_inputs.each_ref().map(|p| fs::read(p).unwrap());
        let branches = tree_bytes(&f.branches);
        let store = RecoveryStore::for_project(&f.path)?;
        let (opened, basis) = Timeline::load_with_recovery_anchor(&f.path)?;
        let basis = basis.context("named open did not provide an exact anchor")?;
        assert_eq!(opened, f.saved);
        assert_eq!(basis, store.anchor()?);
        assert!(store.review(false)?.is_none());
        store.snapshot_anchored(&basis, &f.prior)?;
        let prior = store.review(false)?.context("prior generation not found")?;
        assert_eq!(prior.timeline, f.prior);
        assert_eq!(prior.source, RecoverySource::Journal);
        store.snapshot_anchored(&basis, &f.pending)?;
        let newest = store
            .review(false)?
            .context("newest matching generation not found")?;
        assert_eq!(newest.timeline, f.pending);
        assert_eq!(newest.source, RecoverySource::Journal);
        assert!(newest.generation > prior.generation);
        assert!(store.recheck(&newest)?);
        assert!(
            !store.recheck(&prior)?,
            "a newer generation supersedes an open old offer"
        );
        let mut tampered = newest.clone();
        tampered.timeline.base.clips[1].volume = 0.97;
        assert!(
            !store.recheck(&tampered)?,
            "recheck must bind the reviewed typed edit too"
        );
        let journals = tree_bytes(&f.sidecar);
        assert_eq!(
            Timeline::load(&f.path)?,
            f.saved,
            "review alone never adopts"
        );
        let normal_out = parent.join("Ordinary saved.mp4");
        let candidate_out = parent.join("Explicit candidate.mp4");
        let (before, before_pcm, before_err) = proved_render(
            &tools,
            &Timeline::load(&f.path)?,
            &normal_out,
            fps,
            SAVED_IN,
            SAVED_GAIN,
        )?;
        let (after, after_pcm, after_err) = proved_render(
            &tools,
            &newest.timeline,
            &candidate_out,
            fps,
            RECOVERED_IN,
            RECOVERED_GAIN,
        )?;
        assert!(before != after && before_pcm != after_pcm);
        let verified_before = tools.probe_baked_program(&normal_out, fps)?;
        let verified_after = tools.probe_baked_program(&candidate_out, fps)?;
        assert_eq!(verified_before.1, verified_after.1);
        let ordinal = u64::from(fps);
        let rgba_a = tools.preview_baked_program_frame(
            &verified_before.0,
            verified_before.1,
            ordinal,
            W as u32,
            H as u32,
        )?;
        let rgba_b = tools.preview_baked_program_frame(
            &verified_after.0,
            verified_after.1,
            ordinal,
            W as u32,
            H as u32,
        )?;
        assert_eq!(rgba_a.len(), W * H * 4);
        assert_eq!(rgba_b.len(), rgba_a.len());
        assert!(
            rgba_a != rgba_b,
            "real paused preview differs at the same ordinal"
        );
        assert_eq!(tree_bytes(&f.sidecar), journals);
        assert_eq!(tree_bytes(&f.branches), branches);
        assert_eq!(fs::read(&f.path)?, saved_disk);
        assert_eq!(
            f.movie_inputs.each_ref().map(|p| fs::read(p).unwrap()),
            original_media
        );

        if fps == 60 {
            let latest_file = journals
                .iter()
                .find(|(_, bytes)| {
                    serde_json::from_slice::<Value>(bytes).unwrap_or_default()["generation"]
                        == newest.generation
                })
                .context("v2 newest path not found")?
                .0
                .clone();
            let altered = b"{broken newest record\n";
            fs::write(f.sidecar.join(&latest_file), altered)?;
            let fallback = store
                .review(false)?
                .context("prior valid file must survive corrupt newest")?;
            assert_eq!(fallback.source, RecoverySource::Prior);
            assert_eq!(fallback.generation, prior.generation);
            assert_eq!(fallback.timeline, f.prior);
            assert!(store.recheck(&fallback)?);
            assert!(!store.recheck(&newest).unwrap_or(false));
            let (_, _, err) = proved_render(
                &tools,
                &fallback.timeline,
                &parent.join("Prior fallback.mp4"),
                fps,
                PRIOR_IN,
                PRIOR_GAIN,
            )?;
            assert_eq!(fs::read(f.sidecar.join(latest_file))?, altered);
            assert_eq!(tree_bytes(&f.branches), branches);
            assert_eq!(fs::read(&f.path)?, saved_disk);
            assert_eq!(
                f.movie_inputs.each_ref().map(|p| fs::read(p).unwrap()),
                original_media
            );
            println!(
                "corrupt-newest prior has exact coded source/PCM; max relative residual {err:.6}"
            );
        }
        println!("{fps} fps: {} exact source-labelled frames ×2, 96000 exact AAC presentation samples ×2, physical changed A/B and unchanged .kadrs/.branches/media; independent PCM residual {:.6}", fps * 2, before_err.max(after_err));
    }
    Ok(())
}

#[test]
fn true_same_size_same_mtime_input_edit_and_explicit_save_refuse_old_captured_basis() -> Result<()>
{
    use kadrs::recovery::{RecoveryAnchor, RecoveryStaleAnchor};
    use std::fs::{File, FileTimes, OpenOptions};

    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let path = root.join("Exactly sized.kadrs");
    let mut saved = Timeline::default();
    saved.titles.push(kadrs::timeline::Title {
        id: 1,
        text: "Anchor A".into(),
        start_ms: 0,
        end_ms: 1_000,
        x: 0.1,
        y: 0.1,
        size: 0.16,
        color: [214, 215, 216],
    });
    let saved_anchor = saved
        .save_with_recovery_anchor(&path)?
        .context("named save did not return the exact staged-file anchor")?;
    let store = RecoveryStore::for_project(&path)?;
    let (opened, open_anchor) = Timeline::load_with_recovery_anchor(&path)?;
    let anchor0 = open_anchor.context("named open did not capture the parsed file")?;
    assert_eq!(opened, saved);
    assert_eq!(anchor0, saved_anchor);
    assert_eq!(store.anchor()?, anchor0);
    assert_eq!(RecoveryAnchor::from_file(&mut File::open(&path)?)?, anchor0);
    let original = fs::read(&path)?;
    let mut active = saved.clone();
    active.titles[0].text = "Pending edit".into();
    store.snapshot_anchored(&anchor0, &active)?;
    let old = store.review(false)?.context("expected anchored draft")?;
    assert!(store.recheck(&old)?);
    let side = root.join("Exactly sized.kadrs.autosave");
    let before = tree_bytes(&side);
    let original_stat = fs::metadata(&path)?;
    let modified = original_stat.modified()?;
    let new_bytes = String::from_utf8(original.clone())?
        .replacen("Anchor A", "Anchor B", 1)
        .into_bytes();
    assert_ne!(new_bytes, original);
    assert_eq!(new_bytes.len(), original.len());
    let mut same_inode = OpenOptions::new().write(true).truncate(true).open(&path)?;
    same_inode.write_all(&new_bytes)?;
    same_inode.sync_all()?;
    same_inode.set_times(FileTimes::new().set_modified(modified))?;
    drop(same_inode);
    let stat = fs::metadata(&path)?;
    assert_eq!(
        stat.modified()?,
        modified,
        "mtime on a real ordinary file was restored"
    );
    assert_eq!(stat.len(), original.len() as u64);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            (stat.dev(), stat.ino()),
            (original_stat.dev(), original_stat.ino())
        );
    }
    assert_eq!(Timeline::load(&path)?.titles[0].text, "Anchor B");
    assert_ne!(
        store.anchor()?,
        anchor0,
        "metadata-equivalent bytes have a new anchor"
    );
    assert!(!store.recheck(&old).unwrap_or(false));
    assert!(store.review(false)?.is_none());
    let stale = store.snapshot_anchored(&anchor0, &active).unwrap_err();
    assert!(stale.is::<RecoveryStaleAnchor>());
    assert_eq!(tree_bytes(&side), before);
    assert_eq!(fs::read(&path)?, new_bytes);

    // Capture a genuine ordinary save before a worker can run. A later
    // explicit save must not silently relabel the older in-flight edit.
    let (_, parsed_basis) = Timeline::load_with_recovery_anchor(&path)?;
    let captured = parsed_basis.context("captured basis before newer save")?;
    let mut user_save = saved.clone();
    user_save.titles[0].text = "Explicitly saved following edit".into();
    let next = user_save
        .save_with_recovery_anchor(&path)?
        .context("explicit Save did not return a new exact staged anchor")?;
    let explicitly_saved = fs::read(&path)?;
    assert_eq!(store.anchor()?, next);
    assert_ne!(captured, next);
    let stale = store.snapshot_anchored(&captured, &active).unwrap_err();
    assert!(stale.is::<RecoveryStaleAnchor>());
    assert!(store.review(false)?.is_none());
    assert!(!store.recheck(&old).unwrap_or(false));
    assert_eq!(Timeline::load(&path)?, user_save);
    assert_eq!(fs::read(&path)?, explicitly_saved);
    assert_eq!(tree_bytes(&side), before);
    println!("actual length+mtime substitution and stale pre-Save task both refused publication; originals untouched by recovery");
    Ok(())
}
