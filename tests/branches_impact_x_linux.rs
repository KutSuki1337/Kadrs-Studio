//! Independent saved-sibling and physical-output test of the public
//! BranchStore/Impact X routes. Authored movie and sound are local only.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    branches::{BranchStore, RevisionId},
    branches_impact_x::ImpactXChoice::{KeepCurrent, TakeIncoming},
    branches_impact_x_source::verify_impact_x_source,
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    impact_duck_offset::ImpactDuckOffset,
    impact_flash_offset::ImpactFlashOffset,
    impact_v2::{self, ImpactChroma, ImpactChromaDirection, ImpactManualPreset, ImpactPresetFx},
    impact_x_displacement::ImpactXDisplacement,
    media::{command, MediaTools},
    timeline::{AudioClip, Timeline},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    collections::BTreeMap, ffi::OsString, fs, path::Path, process::Command,
    sync::atomic::AtomicBool,
};

const FPS: u32 = 60;
const W: usize = 96;
const H: usize = 64;
const FRAME: usize = W * H * 3 / 2;
const OWNER: u64 = 47;
const OTHER: u64 = 83;
const BEFORE: i16 = 62;
const TAKE: i16 = -83;
const SAME_LATTICE: i16 = 61;

// Analytic effect at the physical n=12..22. Peak n=16, hold also n=17;
// each entry was calculated from width=96 and phase [0,.25,.5,.75,1,1,
// .8,.6,.4,.2,0], not from the production Plan or any renderer output.
const BEFORE_PIXELS: [isize; 11] = [0, 2, 2, 4, 6, 6, 4, 4, 2, 2, 0];
const TAKE_PIXELS: [isize; 11] = [0, -2, -4, -6, -8, -8, -6, -4, -4, -2, 0];

fn exec(c: &mut Command) -> Result<Vec<u8>> {
    let result = c.output().with_context(|| format!("launch {c:?}"))?;
    ensure!(
        result.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

fn ff(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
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

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let adjacent = tools.ffmpeg().with_file_name("ffprobe");
    let mut c = command(if adjacent.is_file() {
        &adjacent
    } else {
        Path::new("ffprobe")
    });
    Ok(serde_json::from_slice(&exec(
        c.args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(path),
    )?)?)
}

fn fixture(tools: &MediaTools, source: &Path, sound: &Path) -> Result<(Timeline, u64)> {
    // Two physical barcode rails carry N in distinguishable code values.
    // The other nonneutral Y/U/V cells vary by position and physical frame.
    let video = "nullsrc=s=96x64:r=60:d=1,format=yuv420p,geq=lum='if((lt(Y,8)+gte(Y,56))*gte(X,16)*lt(X,48),if(mod(floor(N/pow(2,floor((X-16)/4))),2),200,30),48+mod(29*N+9*X+5*Y,104))':cb='44+mod(5*X+7*Y+3*N,146)':cr='53+mod(11*X+3*Y+5*N,147)',setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709";
    exec(
        ff(tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                video,
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=exprs='0.14*sin(2*PI*419*t)|0.22*sin(2*PI*733*t)':s=48000:d=1:c=stereo",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-qp",
                "0",
                "-preset",
                "ultrafast",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                "colorprim=bt709:transfer=bt709:colormatrix=bt709",
                "-video_track_timescale",
                "120000",
                "-movflags",
                "+write_colr",
                "-color_range",
                "tv",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-c:a",
                "alac",
            ])
            .arg(source),
    )?;
    exec(ff(tools).args([
        "-f", "lavfi", "-i", "aevalsrc=exprs='0.10*cos(2*PI*307*t)|0.12*sin(2*PI*997*t)':s=48000:d=0.75:c=stereo", "-c:a", "pcm_s16le",
    ]).arg(sound))?;

    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, FPS);
    let id = t.append_video(tools.probe(source)?)?;
    let audio_id = t.fresh_id()?;
    t.audio.push(AudioClip {
        id: audio_id,
        path: sound.into(),
        source_duration_ms: 750,
        in_ms: 100,
        out_ms: 600,
        start_ms: 225,
        gain: 0.7,
        track: 0,
    });
    let owner = ImpactPulse {
        id: OWNER,
        peak_sample: 12_800,
        attack_samples: 3_200,
        hold_samples: 800,
        decay_samples: 4_000,
        intensity: 1.0,
        flash: 0.4,
        duck: 0.45,
    };
    t.set_impact_state_with_offsets(
        vec![
            owner,
            ImpactPulse {
                id: OTHER,
                peak_sample: 32_000,
                flash: 0.0,
                duck: 0.0,
                ..owner
            },
        ],
        BTreeMap::from([(
            OWNER,
            ImpactChroma {
                amount: 5,
                direction: ImpactChromaDirection::Right,
                offset_samples: -45,
            },
        )]),
        BTreeMap::from([(OWNER, ImpactDuckOffset::new(-127)?)]),
        BTreeMap::from([(OWNER, ImpactFlashOffset::new(19)?)]),
    )?;
    Ok((shift(&t, BEFORE)?, id))
}

fn shift(t: &Timeline, value: i16) -> Result<Timeline> {
    let mut copy = t.clone();
    copy.set_impact_x_displacement(Some(ImpactXDisplacement::new(OWNER, value)?))?;
    Ok(copy)
}

fn revisions(store: &BranchStore) -> Result<BTreeMap<OsString, Vec<u8>>> {
    // Include any otherwise-hidden partial staged write in the comparison.
    fs::read_dir(store.directory())?
        .map(|e| {
            let e = e?;
            Ok((e.file_name(), fs::read(e.path())?))
        })
        .collect()
}

fn file_of(store: &BranchStore, id: RevisionId) -> std::path::PathBuf {
    store
        .directory()
        .join(format!("revision-{:04}.kbranch", id.get()))
}

fn render(tools: &MediaTools, t: &Timeline, p: &Path) -> Result<()> {
    let opts = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(t)
    };
    render_with_settings(tools, t, p, &opts, |_| {}).with_context(|| format!("compose {p:?}"))
}

fn yuv(tools: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    let bytes = exec(ff(tools).arg("-i").arg(p).args([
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
    assert_eq!(bytes.len(), FPS as usize * FRAME);
    Ok(bytes)
}

fn ordinal(frame: &[u8], shift: isize) -> usize {
    let rail = |y: usize| {
        (0..8)
            .map(|b| {
                let x = (18 + 4 * b as isize + shift) as usize;
                usize::from(frame[y * W + x] > 137) << b
            })
            .sum::<usize>()
    };
    let n = rail(3);
    assert_eq!(n, rail(H - 4));
    n
}

fn verify_shift(control: &[u8], shifted: &[u8], delta: isize, n: usize) {
    assert_eq!(
        ordinal(shifted, delta),
        n,
        "physical picture identity after horizontal displacement"
    );
    for (offset, w, h, d) in [
        (0, W, H, delta),
        (W * H, W / 2, H / 2, delta / 2),
        (W * H * 5 / 4, W / 2, H / 2, delta / 2),
    ] {
        for y in 0..h {
            for x in 0..w {
                let src = (x as isize - d).clamp(0, w as isize - 1) as usize;
                assert_eq!(
                    shifted[offset + y * w + x],
                    control[offset + y * w + src],
                    "frame {n}, plane {offset}, x {x}, y {y}, shift {d}"
                );
            }
        }
    }
}

fn av(tools: &MediaTools, p: &Path) -> Result<(Value, Value, Vec<u8>)> {
    let video = probe(tools,p,&["-select_streams", "v:0", "-show_frames", "-show_streams", "-show_entries",
        "stream=codec_name,width,height,time_base,start_pts,duration_ts,color_range,color_space,color_transfer,color_primaries:frame=best_effort_timestamp"])?;
    assert_eq!(video["streams"][0]["time_base"], "1/60");
    assert_eq!(video["streams"][0]["start_pts"], 0);
    assert_eq!(video["streams"][0]["duration_ts"], FPS);
    let frames = video["frames"].as_array().context("emitted pictures")?;
    assert_eq!(frames.len(), FPS as usize);
    for (i, p) in frames.iter().enumerate() {
        assert_eq!(p["best_effort_timestamp"], i);
    }
    let audio = probe(tools,p,&["-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "stream=codec_name,channels,time_base,start_pts,duration_ts:packet=pts,duration,data_hash,side_data_list"])?;
    let stream = &audio["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(stream["time_base"], "1/48000");
    assert_eq!(stream["duration_ts"], 48_000);
    assert_eq!(stream["channels"], 2);
    let mut end = -1024;
    for packet in audio["packets"]
        .as_array()
        .context("physical AAC packets")?
    {
        assert_eq!(packet["pts"], end);
        assert!(packet["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:")));
        end += packet["duration"].as_i64().context("AAC duration")?;
    }
    assert_eq!(end, 48_000);
    let pcm = exec(ff(tools).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!(pcm.len() >= 48_000 * 4 && pcm.chunks_exact(4).any(|p| p[..2] != p[2..]));
    Ok((video, audio, pcm))
}

#[test]
fn one_confirmed_signed_impact_x_take_is_atomic_and_uses_physical_same_frame() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let source = root.join("Moving two rails.mov");
    let a1 = root.join("Independent stereo A1.wav");
    let (parent, clip) = fixture(&tools, &source, &a1)?;
    let original = fs::read(&source)?;
    let sound = fs::read(&a1)?;
    for (n, f) in yuv(&tools, &source)?.chunks_exact(FRAME).enumerate() {
        assert_eq!(ordinal(f, 0), n, "real original physical ordinal");
    }
    let canonical = root.join("Canonical before Take.kadrs");
    parent.save(&canonical)?;
    let bytes = fs::read(&canonical)?;
    let baseline: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(baseline["version"], 57);
    let store = BranchStore::for_project(&canonical)?;
    let ancestor = store.snapshot("Ordinary common original", &parent)?;
    let now = store.snapshot_impact_x_child("Current right +62", &parent, ancestor.id, clip)?;
    let incoming = shift(&parent, TAKE)?;
    let other = store.snapshot_impact_x_child("Incoming left −83", &incoming, ancestor.id, clip)?;
    assert_eq!(now.parent, Some(ancestor.id));
    assert_eq!(other.parent, Some(ancestor.id));
    for id in [now.id, other.id] {
        let doc: Value = serde_json::from_slice(&fs::read(file_of(&store, id))?)?;
        assert_eq!(
            doc["version"], 2,
            "existing anchored v2, no Branches wire upgrade"
        );
    }

    let ready = || store.prepare_impact_x_sibling(now.id, other.id, &parent, clip);
    let cancel = AtomicBool::new(false);
    let pending = ready()?;
    assert_eq!(
        (
            pending.base().id,
            pending.current().id,
            pending.incoming().id
        ),
        (ancestor.id, now.id, other.id)
    );
    let r = pending.review();
    assert_eq!(r.values(), [BEFORE, BEFORE, TAKE]);
    assert_eq!((r.clip_id(), r.pulse_id(), r.fps()), (clip, OWNER, FPS));
    assert_eq!(r.source_path(), source.canonicalize()?.as_path());
    assert_eq!(r.audio_path(), Some(a1.canonicalize()?.as_path()));
    assert!(r.can_take());
    let before = revisions(&store)?;
    assert!(verify_impact_x_source(&tools, r, &parent, &AtomicBool::new(true)).is_err());
    let witness = verify_impact_x_source(&tools, r, &parent, &cancel)?;
    assert!(!witness.same_quantized_schedule());
    let picture = witness
        .frame()
        .context("an actual A/B still for authorized Take")?;
    assert_eq!(
        (picture.width, picture.height, picture.fps, picture.frame),
        (W as u32, H as u32, FPS, 16)
    );
    assert_eq!(picture.before.len(), W * H * 4);
    assert_eq!(picture.after.len(), picture.before.len());
    assert!(
        picture.before != picture.after,
        "distinct physical old/right and incoming/left stills"
    );
    witness.revalidate(r)?;
    assert_eq!(
        revisions(&store)?,
        before,
        "Compare and Cancel don't create a revision"
    );
    assert!(store
        .commit_impact_x_sibling(&pending, &parent, KeepCurrent, &witness)?
        .is_none());
    assert_eq!(revisions(&store)?, before);

    // Neither impure descendants nor generic selective routes can change X.
    let mut unbound = parent.clone();
    unbound.set_impact_x_displacement(None)?;
    let mut shifted_marker = incoming.clone();
    shifted_marker.impact_pulses[0].attack_samples += 1;
    let mut changed_audio = incoming.clone();
    changed_audio.audio[0].gain = 0.61;
    let mut retargeted = incoming.clone();
    retargeted.set_impact_x_displacement(Some(ImpactXDisplacement::new(OTHER, TAKE)?))?;
    let mut locked = parent.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    for bad in [
        &unbound,
        &shifted_marker,
        &changed_audio,
        &retargeted,
        &locked,
    ] {
        assert!(store
            .snapshot_impact_x_child("Forbidden mixed edit", bad, ancestor.id, clip)
            .is_err());
        assert_eq!(revisions(&store)?, before);
    }
    assert!(store
        .snapshot_impact_x_child("Wrong clip", &incoming, ancestor.id, clip + 1)
        .is_err());
    assert!(store
        .snapshot_impact_x_child("Not an ordinary parent", &incoming, now.id, clip)
        .is_err());
    assert!(store
        .snapshot_child("Old generic child", &incoming, ancestor.id)
        .is_err());
    assert!(store
        .prepare_impact_x_sibling(now.id, now.id, &parent, clip)
        .is_err());
    assert!(store
        .prepare_impact_x_sibling(now.id, ancestor.id, &parent, clip)
        .is_err());
    assert!(store
        .prepare_impact_x_sibling(now.id, other.id, &changed_audio, clip)
        .is_err());
    assert!(verify_impact_x_source(&tools, r, &changed_audio, &cancel).is_err());
    for choice in [KeepCurrent, TakeIncoming] {
        assert!(store
            .commit_impact_x_sibling(&pending, &changed_audio, choice, &witness)
            .is_err());
    }
    assert_eq!(revisions(&store)?, before);

    let equal_child =
        store.snapshot_impact_x_child("Second equal left", &incoming, ancestor.id, clip)?;
    let changed_here = shift(&parent, -43)?;
    let conflicted = store.snapshot_impact_x_child(
        "Current independently left −43",
        &changed_here,
        ancestor.id,
        clip,
    )?;
    let no_change =
        store.snapshot_impact_x_child("Second parent-equivalent", &parent, ancestor.id, clip)?;
    let near = shift(&parent, SAME_LATTICE)?;
    let quant = store.snapshot_impact_x_child(
        "Different authored value, same lattice",
        &near,
        ancestor.id,
        clip,
    )?;
    let unrelated_parent = store.snapshot("A different ordinary parent", &parent)?;
    let unrelated =
        store.snapshot_impact_x_child("Other family", &incoming, unrelated_parent.id, clip)?;
    assert!(store
        .prepare_impact_x_sibling(now.id, unrelated.id, &parent, clip)
        .is_err());

    let refusals = revisions(&store)?;
    for (here_id, there_id, live, values) in [
        (other.id, equal_child.id, &incoming, [BEFORE, TAKE, TAKE]),
        (other.id, now.id, &incoming, [BEFORE, TAKE, BEFORE]),
        (now.id, no_change.id, &parent, [BEFORE, BEFORE, BEFORE]),
        (conflicted.id, other.id, &changed_here, [BEFORE, -43, TAKE]),
    ] {
        let blocked = store.prepare_impact_x_sibling(here_id, there_id, live, clip)?;
        assert_eq!(blocked.review().values(), values);
        assert!(!blocked.review().can_take());
        let proof = verify_impact_x_source(&tools, blocked.review(), live, &cancel)?;
        assert!(proof.frame().is_none() && !proof.same_quantized_schedule());
        assert!(store
            .commit_impact_x_sibling(&blocked, live, KeepCurrent, &proof)?
            .is_none());
        // A disabled Take may be refused or reported as no-op for equal
        // values, but must never return a timeline or write a checkpoint.
        assert!(!matches!(
            store.commit_impact_x_sibling(&blocked, live, TakeIncoming, &proof),
            Ok(Some(_))
        ));
        assert_eq!(revisions(&store)?, refusals);
    }
    let same = store.prepare_impact_x_sibling(now.id, quant.id, &parent, clip)?;
    assert!(
        same.review().can_take(),
        "only the dependent physical gate has lattice evidence"
    );
    let no_picture = verify_impact_x_source(&tools, same.review(), &parent, &cancel)?;
    assert!(no_picture.frame().is_none() && no_picture.same_quantized_schedule());
    assert!(store
        .commit_impact_x_sibling(&same, &parent, KeepCurrent, &no_picture)?
        .is_none());
    assert!(store
        .commit_impact_x_sibling(&same, &parent, TakeIncoming, &no_picture)
        .is_err());
    assert!(
        store
            .commit_impact_x_sibling(&pending, &parent, TakeIncoming, &no_picture)
            .is_err(),
        "wrong signed comparison witness"
    );
    assert_eq!(revisions(&store)?, refusals);

    let alien = root.join("Unrelated canonical same bytes.kadrs");
    fs::write(&alien, &bytes)?;
    let alien_store = BranchStore::for_project(&alien)?;
    assert!(alien_store
        .commit_impact_x_sibling(&pending, &parent, TakeIncoming, &witness)
        .is_err());
    assert!(!alien_store.directory().exists());
    for path in [
        canonical.clone(),
        file_of(&store, ancestor.id),
        file_of(&store, now.id),
        file_of(&store, other.id),
    ] {
        let p = ready()?;
        // Byte-only changes still make otherwise semantically identical
        // live project/revision material stale; no writes to the dirty copy.
        let intact = fs::read(&path)?;
        let mut tampered = intact.clone();
        tampered.extend(b"  \n");
        fs::write(&path, &tampered)?;
        let dirty = revisions(&store)?;
        assert!(
            store
                .commit_impact_x_sibling(&p, &parent, TakeIncoming, &witness)
                .is_err(),
            "stale material {path:?}"
        );
        assert_eq!(revisions(&store)?, dirty);
        assert_eq!(fs::read(&path)?, tampered);
        fs::write(path, intact)?;
    }
    assert_eq!(revisions(&store)?, refusals);
    assert_eq!(fs::read(&canonical)?, bytes);

    for path in [&source, &a1] {
        let p = ready()?;
        let proof = verify_impact_x_source(&tools, p.review(), &parent, &cancel)?;
        let held = path.with_extension("held-original");
        fs::rename(path, &held)?;
        fs::copy(&held, path)?; // same path and bytes; different physical file
        assert!(proof.revalidate(p.review()).is_err());
        for choice in [KeepCurrent, TakeIncoming] {
            assert!(
                store
                    .commit_impact_x_sibling(&p, &parent, choice, &proof)
                    .is_err(),
                "substituted original {path:?}"
            );
        }
        assert_eq!(revisions(&store)?, refusals);
        fs::remove_file(path)?;
        fs::rename(held, path)?;
    }

    let p = ready()?;
    let proof = verify_impact_x_source(&tools, p.review(), &parent, &cancel)?;
    let merged = store
        .commit_impact_x_sibling(&p, &parent, TakeIncoming, &proof)?
        .context("one effective signed change")?;
    assert_eq!(merged.timeline, incoming);
    assert_eq!(store.load(merged.safety_revision.id)?.1, parent);
    let mut with_safety = revisions(&store)?;
    assert_eq!(with_safety.len(), refusals.len() + 1);
    with_safety.retain(|name, _| refusals.contains_key(name));
    assert_eq!(
        with_safety, refusals,
        "all original sibling, parent and unrelated snapshots are byte-identical"
    );
    assert!(store
        .commit_impact_x_sibling(&p.clone(), &parent, TakeIncoming, &proof)
        .is_err());
    assert_eq!(revisions(&store)?.len(), refusals.len() + 1);
    assert_eq!(fs::read(&canonical)?, bytes, "no canonical autowrite");
    assert_eq!(fs::read(&source)?, original);
    assert_eq!(fs::read(&a1)?, sound);

    let applied = root.join("Manually saved Take.kadrs");
    merged.timeline.save(&applied)?;
    let reopened = Timeline::load(&applied)?;
    assert_eq!(reopened, incoming);
    let mut authored: Value = serde_json::from_slice(&fs::read(&applied)?)?;
    assert_eq!(authored["version"], 57);
    let v = &mut authored["timeline"]["impact_x_displacement"]["permille"];
    assert_eq!(*v, TAKE);
    *v = BEFORE.into();
    assert_eq!(
        authored, baseline,
        "only v57 serialized scalar differs, not the marker or original"
    );
    let legacy = root.join("Old v55 only Flash offsets.kadrs");
    unbound.save(&legacy)?;
    let old_wire: Value = serde_json::from_slice(&fs::read(&legacy)?)?;
    assert_eq!(old_wire["version"], 55);
    assert!(old_wire["timeline"].get("impact_x_displacement").is_none());
    assert_eq!(Timeline::load(&legacy)?, unbound);
    assert!(store
        .snapshot_impact_x_child(
            "Legacy no X parent is not eligible",
            &parent,
            store.snapshot("Old branch shape", &unbound)?.id,
            clip
        )
        .is_err());
    let preset = |t: &Timeline| ImpactManualPreset {
        fx: ImpactPresetFx {
            shape: t.impact_pulses[0].preset(),
            chroma: t.impact_chroma.get(&OWNER).copied(),
        },
        duck_offset: t.impact_duck_offsets.get(&OWNER).copied(),
        flash_offset: t.impact_flash_offsets.get(&OWNER).copied(),
    };
    let (pa, pb) = (root.join("Original.kimpact"), root.join("Taken.kimpact"));
    impact_v2::write_impact_manual_preset_new(&pa, &preset(&parent))?;
    impact_v2::write_impact_manual_preset_new(&pb, &preset(&reopened))?;
    assert_eq!(fs::read(&pa)?, fs::read(&pb)?);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&pa)?)?["version"],
        4
    );
    assert_eq!(impact_v2::read_impact_manual_preset(&pb)?, preset(&parent));

    let control = root.join("Stock Flash Chroma Duck only.mp4");
    let old = root.join("Current right.mp4");
    let new = root.join("Expected Incoming left.mp4");
    let got = root.join("Adopted public renderer.mp4");
    for (cut, file) in [
        (&unbound, &control),
        (&parent, &old),
        (&incoming, &new),
        (&reopened, &got),
    ] {
        render(&tools, cut, file)?;
    }
    assert_eq!(
        fs::read(&new)?,
        fs::read(&got)?,
        "adopted complete MP4 equals the independently saved Incoming"
    );
    let (meta, aac, pcm) = av(&tools, &control)?;
    for file in [&old, &got] {
        let (seen, sound, decoded) = av(&tools, file)?;
        assert_eq!(seen, meta, "video PTS, geometry and inherited color tags");
        assert_eq!(sound, aac, "AAC exact payload and clock records");
        assert!(decoded == pcm, "entire decoded stereo PCM");
    }
    assert_eq!(meta["streams"][0]["color_range"], "tv");
    assert_eq!(meta["streams"][0]["color_space"], "bt709");
    for (n, ((base, old), new)) in yuv(&tools, &control)?
        .chunks_exact(FRAME)
        .zip(yuv(&tools, &old)?.chunks_exact(FRAME))
        .zip(yuv(&tools, &got)?.chunks_exact(FRAME))
        .enumerate()
    {
        let (a, b) = if (12..23).contains(&n) {
            (BEFORE_PIXELS[n - 12], TAKE_PIXELS[n - 12])
        } else {
            (0, 0)
        };
        verify_shift(base, old, a, n);
        verify_shift(base, new, b, n);
        if a == 0 && b == 0 {
            assert_eq!(old, new);
        }
    }
    eprintln!("60p Branches Impact X: one protected safety, A/B physical #16, exact old/+62 and adopted/−83 Y/U/V, stock Flash/Chroma/Duck and exact stereo PCM/AAC preserved");
    Ok(())
}
