use anyhow::Result;
use kadrs::catalog_assets::sha256_hex;
use kadrs::catalog_portable::{
    verify_portable_copy, write_portable_copy, MAX_PORTABLE_ASSET_BYTES,
};
use kadrs::catalog_synth::{sound_info, wav_bytes, SoundId};
use kadrs::catalog_templates::sound_candidate;
use kadrs::model::{Clip, Media};
use kadrs::timeline::Timeline;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn imported(path: &Path) -> Timeline {
    let mut t = Timeline::default();
    t.base.clips.push(Clip {
        id: 1,
        media: Media {
            path: path.to_owned(),
            duration_ms: 4_000,
            has_audio: false,
        },
        in_ms: 100,
        out_ms: 3_900,
        blur_frames: 0,
        volume: 1.0,
    });
    t
}

#[test]
fn copies_exact_original_once_preserves_relative_project_version_and_can_relocate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let old = root.path().join("old");
    fs::create_dir(&old)?;
    let raw = old.join("archive name with unicode Ю.mov");
    fs::write(
        &raw,
        b"local payload the editable project already references",
    )?;
    let id = SoundId::PulseLoop;
    let wav = old.join(sound_info(id).filename);
    let wave = wav_bytes(id)?;
    fs::write(&wav, &wave)?;
    let t = sound_candidate(&imported(&raw), id, 100, &wav)?;
    let t = sound_candidate(&t, id, 9000, &wav)?;
    let protected = t.clone();
    let dest = root.path().join("portable");
    let cancel = AtomicBool::new(false);
    let receipt = write_portable_copy(&t, &dest, &cancel)?;
    assert_eq!(t, protected);
    assert_eq!(receipt.assets, 2);
    assert_eq!(receipt.bytes, fs::metadata(&raw)?.len() + wave.len() as u64);
    assert_eq!(fs::read(&wav)?, wave);
    let file = fs::read(&receipt.project_file)?;
    let d: Value = serde_json::from_slice(&file)?;
    assert_eq!(
        d["timeline"]["base"]["clips"][0]["media"]["path"],
        "media/input-001.mov"
    );
    assert_eq!(
        d["timeline"]["audio"][0]["path"],
        d["timeline"]["audio"][1]["path"]
    );
    assert!(!String::from_utf8_lossy(&file).contains("archive name"));
    let relocated = root.path().join("different folder");
    fs::rename(&dest, &relocated)?;
    fs::rename(&old, root.path().join("old no longer reachable"))?;
    let check = verify_portable_copy(&relocated, &cancel)?;
    let reopened = Timeline::load(&check.project_file)?;
    assert_eq!(reopened.audio.len(), 2);
    assert_eq!(reopened.audio[0].start_ms, 100);
    assert_eq!(reopened.audio[1].start_ms, 9000);
    assert_eq!(reopened.base.clips[0].in_ms, 100);
    assert_eq!(fs::read(&reopened.audio[0].path)?, wave);
    assert!(reopened.base.clips[0].media.path.starts_with(&relocated));
    assert_ne!(reopened.audio[0].path, wav);
    Ok(())
}

#[test]
fn no_overwrite_cancellation_oversized_and_forged_original_leave_no_package() -> Result<()> {
    let d = tempfile::tempdir()?;
    let bad = d.path().join("fake.mov");
    fs::write(&bad, b"original input")?;
    let cut = imported(&bad);
    let existing = d.path().join("occupied");
    fs::create_dir(&existing)?;
    fs::write(existing.join("owner"), b"unrelated data")?;
    let not = AtomicBool::new(false);
    let yes = AtomicBool::new(true);
    assert!(write_portable_copy(&cut, &existing, &not).is_err());
    assert_eq!(fs::read(existing.join("owner"))?, b"unrelated data");
    let out = d.path().join("must not exist");
    assert!(write_portable_copy(&cut, &out, &yes).is_err());
    assert!(!out.exists());
    fs::OpenOptions::new()
        .write(true)
        .open(&bad)?
        .set_len(MAX_PORTABLE_ASSET_BYTES + 1)?;
    assert!(write_portable_copy(&cut, &out, &not).is_err());
    assert!(!out.exists());
    let fake = d.path().join(sound_info(SoundId::Signal).filename);
    let mut bytes = wav_bytes(SoundId::Signal)?;
    bytes[50] ^= 7;
    fs::write(&fake, &bytes)?;
    let cut = sound_candidate(&Timeline::default(), SoundId::Signal, 0, &fake)?;
    assert!(write_portable_copy(&cut, &out, &not).is_err());
    assert_eq!(fs::read(&fake)?, bytes);
    assert!(!out.exists());
    Ok(())
}

#[test]
fn checksum_and_reference_escape_detection_are_independent() -> Result<()> {
    let d = tempfile::tempdir()?;
    let p = d.path().join("source.mov");
    fs::write(&p, b"12 bytes ok!")?;
    let root = d.path().join("safe");
    let cancel = AtomicBool::new(false);
    let receipt = write_portable_copy(&imported(&p), &root, &cancel)?;
    let media = root.join("media/input-001.mov");
    fs::write(&media, b"12 bytes no!")?;
    assert!(verify_portable_copy(&root, &cancel).is_err());
    fs::write(&media, b"12 bytes ok!")?;
    assert!(verify_portable_copy(&root, &cancel).is_ok());
    let mut project: Value = serde_json::from_slice(&fs::read(&receipt.project_file)?)?;
    project["timeline"]["base"]["clips"][0]["media"]["path"] = "media/../input-001.mov".into();
    let bytes = serde_json::to_vec(&project)?;
    fs::write(&receipt.project_file, &bytes)?;
    let mut manifest: Value = serde_json::from_slice(&fs::read(&receipt.manifest_file)?)?;
    manifest["project_sha256"] = sha256_hex(&bytes).into();
    fs::write(&receipt.manifest_file, serde_json::to_vec(&manifest)?)?;
    assert!(verify_portable_copy(&root, &cancel).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn symbolic_source_and_symbolic_target_are_never_followed() -> Result<()> {
    use std::os::unix::fs::symlink;
    let d = tempfile::tempdir()?;
    let p = d.path().join("real.mov");
    fs::write(&p, b"unchanged")?;
    let alias = d.path().join("alias.mov");
    symlink(&p, &alias)?;
    let out = d.path().join("reference");
    let cancel = AtomicBool::new(false);
    assert!(write_portable_copy(&imported(&alias), &out, &cancel).is_err());
    assert!(!out.exists());
    let protected = d.path().join("protected");
    fs::create_dir(&protected)?;
    fs::write(protected.join("sentinel"), b"leave alone")?;
    symlink(&protected, &out)?;
    assert!(write_portable_copy(&imported(&p), &out, &cancel).is_err());
    assert_eq!(fs::read(protected.join("sentinel"))?, b"leave alone");
    assert_eq!(fs::read(&p)?, b"unchanged");
    Ok(())
}
