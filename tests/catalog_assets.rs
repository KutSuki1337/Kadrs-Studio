//! Known-reference digest tests and real local no-clobber materialization.

use anyhow::Result;
use kadrs::{
    catalog_assets::{
        builtin_sound_sha256, check_builtin_sound, ensure_sound, known_sound_name, sha256_hex,
        Sha256, MAX_BUILTIN_SOUND_BYTES, ORIGINALS_DIR,
    },
    catalog_synth::{sound_info, wav_bytes, SoundId},
    timeline::Timeline,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn project(parent: &Path) -> Result<PathBuf> {
    let save = parent.join("Stored local edit.kadrs");
    Timeline::default().save(&save)?;
    Ok(save)
}

#[test]
fn sha256_matches_known_vectors_and_arbitrary_increment_splits() {
    let vectors = [
        (
            "",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            "abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
    ];
    for (input, digest) in vectors {
        assert_eq!(sha256_hex(input.as_bytes()), digest);
        for at in 0..=input.len() {
            let mut sha = Sha256::new();
            sha.update(&input.as_bytes()[..at]);
            sha.update(&[]);
            sha.update(&input.as_bytes()[at..]);
            assert_eq!(sha.finish_hex(), digest);
        }
    }
    let input = vec![b'a'; 1_000_000];
    let digest = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";
    for stride in [1, 55, 56, 63, 64, 65, 1024, 16_371] {
        let mut sha = Sha256::new();
        for part in input.chunks(stride) {
            sha.update(part);
        }
        assert_eq!(sha.finish_hex(), digest);
    }
}

#[test]
fn builtins_pin_generated_wave_and_reuse_one_named_local_asset() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let saved = project(dir.path())?;
    let before = fs::read(&saved)?;
    let folder = dir.path().join(ORIGINALS_DIR);
    assert!(!folder.exists(), "saving alone creates no catalog folder");
    for (id, length, pin) in [
        (
            SoundId::Signal,
            144_044,
            "e60fa1546f2e97a24b7cef24f608d670cc7f62f4c60a1d3eddf98317195c5e33",
        ),
        (
            SoundId::PulseLoop,
            768_044,
            "01d3764d2fd513a82c573cb2070cca6fcf35142565640707d3e6b27b82e71322",
        ),
        (
            SoundId::AirRise,
            345_644,
            "711d74375b4e6ab5e0b109da57a47298e4e378636962030359abded7be2d4c6d",
        ),
    ] {
        let known = sound_info(id).filename;
        assert_eq!(known_sound_name(known), Some(id));
        assert_eq!(sha256_hex(&wav_bytes(id)?), pin);
        assert_eq!(builtin_sound_sha256(id), pin);
        let path = ensure_sound(&saved, id)?;
        assert_eq!(path, folder.join(known));
        assert_eq!(fs::metadata(&path)?.len(), length);
        assert_eq!(fs::read(&path)?, wav_bytes(id)?);
        check_builtin_sound(&path, id)?;
        assert_eq!(ensure_sound(&saved, id)?, path);
    }
    // Portability verifies a staged .part while its writer is still open,
    // using the known ID rather than relying on a recognizable file name.
    let mut staged = tempfile::Builder::new()
        .suffix(".part")
        .tempfile_in(dir.path())?;
    staged.write_all(&wav_bytes(SoundId::Signal)?)?;
    staged.as_file().sync_all()?;
    check_builtin_sound(staged.path(), SoundId::Signal)?;
    assert!(check_builtin_sound(staged.path(), SoundId::AirRise).is_err());
    assert_eq!(fs::read_dir(&folder)?.count(), 3);
    assert_eq!(fs::read(&saved)?, before);
    for input in [
        "other.wav",
        "KADRS-originals-v1-signal.wav",
        "../kadrs-originals-v1-signal.wav",
        "Kadrs Originals v1/kadrs-originals-v1-signal.wav",
        "kadrs-originals-v1-signal.wav ",
    ] {
        assert!(known_sound_name(input).is_none());
    }
    Ok(())
}

#[test]
fn refusal_leaves_missing_projects_and_existing_user_targets_intact() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join(ORIGINALS_DIR);
    assert!(ensure_sound(&dir.path().join("not saved.kadrs"), SoundId::Signal).is_err());
    let wrong = dir.path().join("not a project.txt");
    fs::write(&wrong, b"never use this as a project")?;
    assert!(ensure_sound(&wrong, SoundId::Signal).is_err());
    assert!(!folder.exists());
    let saved = project(dir.path())?;
    let before = fs::read(&saved)?;
    fs::write(&folder, b"unrelated user file")?;
    assert!(ensure_sound(&saved, SoundId::Signal).is_err());
    assert_eq!(fs::read(&folder)?, b"unrelated user file");
    fs::remove_file(&folder)?;
    fs::create_dir(&folder)?;

    let name = sound_info(SoundId::Signal).filename;
    let target = folder.join(name);
    let mut altered = wav_bytes(SoundId::Signal)?;
    altered[65] ^= 0x80; // same filename and length are not provenance
    fs::write(&target, &altered)?;
    assert!(check_builtin_sound(&target, SoundId::Signal).is_err());
    assert!(ensure_sound(&saved, SoundId::Signal).is_err());
    assert_eq!(fs::read(&target)?, altered);
    assert_eq!(fs::read_dir(&folder)?.count(), 1);
    fs::remove_file(&target)?;
    fs::create_dir(&target)?;
    assert!(ensure_sound(&saved, SoundId::Signal).is_err());
    assert!(target.is_dir());
    fs::remove_dir(&target)?;
    fs::File::create(&target)?.set_len(MAX_BUILTIN_SOUND_BYTES + 1)?;
    assert!(check_builtin_sound(&target, SoundId::Signal).is_err());
    assert!(ensure_sound(&saved, SoundId::Signal).is_err());
    assert_eq!(fs::metadata(&target)?.len(), MAX_BUILTIN_SOUND_BYTES + 1);
    assert_eq!(fs::read(&saved)?, before);
    Ok(())
}

#[test]
fn regular_hardlink_is_not_a_valid_target_even_with_correct_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let save = project(dir.path())?;
    let original = dir.path().join("unrelated exact PCM.wav");
    let bytes = wav_bytes(SoundId::Signal)?;
    fs::write(&original, &bytes)?;
    let folder = dir.path().join(ORIGINALS_DIR);
    fs::create_dir(&folder)?;
    let linked = folder.join(sound_info(SoundId::Signal).filename);
    fs::hard_link(&original, &linked)?;
    assert!(check_builtin_sound(&linked, SoundId::Signal).is_err());
    assert!(ensure_sound(&save, SoundId::Signal).is_err());
    assert_eq!(fs::read(&original)?, bytes);
    assert_eq!(fs::read(&linked)?, bytes);
    assert_eq!(fs::read_dir(folder)?.count(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn aliases_and_dangling_targets_cannot_redirect_publication() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let save = project(dir.path())?;
    let folder = dir.path().join(ORIGINALS_DIR);
    let outside = tempfile::tempdir()?;
    symlink(outside.path(), &folder)?;
    assert!(ensure_sound(&save, SoundId::Signal).is_err());
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    assert!(fs::symlink_metadata(&folder)?.file_type().is_symlink());
    fs::remove_file(&folder)?;
    fs::create_dir(&folder)?;

    let other = outside.path().join("unsuspecting externally chosen WAV");
    let bytes = wav_bytes(SoundId::Signal)?;
    fs::write(&other, &bytes)?;
    let target = folder.join(sound_info(SoundId::Signal).filename);
    symlink(&other, &target)?;
    assert!(ensure_sound(&save, SoundId::Signal).is_err());
    assert!(check_builtin_sound(&target, SoundId::Signal).is_err());
    assert_eq!(fs::read(&other)?, bytes);
    fs::remove_file(&target)?;
    let absent = outside.path().join("not even created.wav");
    symlink(&absent, &target)?;
    assert!(ensure_sound(&save, SoundId::Signal).is_err());
    assert!(!absent.exists());
    assert!(fs::symlink_metadata(&target)?.file_type().is_symlink());

    let alias = outside.path().join("saved-alias.kadrs");
    symlink(&save, &alias)?;
    assert!(ensure_sound(&alias, SoundId::AirRise).is_err());
    assert!(!outside.path().join(ORIGINALS_DIR).exists());
    let parent_alias = outside.path().join("through-alias");
    symlink(dir.path(), &parent_alias)?;
    assert!(ensure_sound(
        &parent_alias.join(save.file_name().unwrap()),
        SoundId::AirRise
    )
    .is_err());
    assert!(!folder.join(sound_info(SoundId::AirRise).filename).exists());
    Ok(())
}

#[test]
fn simultaneous_materialization_returns_same_verified_destination() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let save = project(dir.path())?;
    let gate = std::sync::Barrier::new(4);
    let paths = std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    ensure_sound(&save, SoundId::PulseLoop)
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Result<Vec<_>>>()
    })?;
    assert!(paths.iter().all(|p| p == &paths[0]));
    check_builtin_sound(&paths[0], SoundId::PulseLoop)?;
    assert_eq!(
        fs::read_dir(paths[0].parent().unwrap())?.count(),
        1,
        "no leaked stage files"
    );
    Ok(())
}
