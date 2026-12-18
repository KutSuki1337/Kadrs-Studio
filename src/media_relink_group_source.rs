//! One live, exact original-file witness for a reviewed V1 relink group.
//! The caller owns the exact project's member IDs, old locator and the final
//! Apply check. This module has no project write or per-member media I/O.

use crate::{
    media_relink_identity::RelinkGroupPin,
    media_relink_source::{measure_relink_source, require_missing_original, RelinkWitness},
};
use anyhow::{ensure, Result};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

/// Verify the full stored byte identity of another local file while the
/// recorded original really is missing. There is one bounded streaming read
/// for the entire group, regardless of the number of member clips.
pub fn prove_relink_group_candidate(
    old: &Path,
    candidate: &Path,
    pin: &RelinkGroupPin,
    cancel: &AtomicBool,
) -> Result<RelinkWitness> {
    prove_with(old, candidate, pin, cancel, measure_relink_source)
}

fn prove_with(
    old: &Path,
    candidate: &Path,
    pin: &RelinkGroupPin,
    cancel: &AtomicBool,
    measure_once: impl FnOnce(&Path, &AtomicBool) -> Result<RelinkWitness>,
) -> Result<RelinkWitness> {
    check_cancel(cancel)?;
    pin.validate()?;
    ensure!(
        old != candidate,
        "Для группы V1 выберите файл по другому пути"
    );
    require_missing_original(old)?;
    check_cancel(cancel)?;
    let proof = measure_once(candidate, cancel)?;
    ensure!(
        proof.path() != old && proof.fingerprint() == &pin.fingerprint,
        "Выбранный файл не совпадает с исходником группы V1 по размеру и SHA-256"
    );
    check_cancel(cancel)?;
    require_missing_original(old)?;
    proof.revalidate()?;
    check_cancel(cancel)?;
    Ok(proof)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка исходника группы V1 отменена"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_relink_identity::{RelinkFingerprint, MAX_RELINK_GROUP_CLIPS};
    use std::{cell::Cell, fs, path::PathBuf};

    const ORIGINAL: &[u8] = b"Distinct whole bytes of the V1 source.";

    fn pin(ids: Vec<u64>) -> RelinkGroupPin {
        RelinkGroupPin {
            clip_ids: ids,
            fingerprint: RelinkFingerprint {
                bytes: ORIGINAL.len() as u64,
                sha256: crate::catalog_assets::sha256_hex(ORIGINAL),
            },
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("старая папка").join("исходник.mov");
        let candidate = directory.path().join("Точная копия • новая.mov");
        fs::write(&candidate, ORIGINAL).unwrap();
        (directory, old, candidate)
    }

    #[test]
    fn actual_file_only_once_for_two_or_sixteen_members() {
        let (_keep, old, candidate) = fixture();
        let running = AtomicBool::new(false);
        for members in [2, MAX_RELINK_GROUP_CLIPS] {
            let pin = pin((1..=members as u64).collect());
            let reads = Cell::new(0);
            let witness = prove_with(&old, &candidate, &pin, &running, |path, cancel| {
                reads.set(reads.get() + 1);
                measure_relink_source(path, cancel)
            })
            .unwrap();
            assert_eq!(reads.get(), 1);
            assert_eq!(witness.fingerprint(), &pin.fingerprint);
            assert_eq!(witness.path(), candidate.canonicalize().unwrap());
            witness.revalidate().unwrap();
        }
        assert_eq!(fs::read(&candidate).unwrap(), ORIGINAL);
        require_missing_original(&old).unwrap();
    }

    #[test]
    fn invalid_group_cancellation_or_existing_old_never_reads_candidate() {
        let (_keep, old, candidate) = fixture();
        let running = AtomicBool::new(false);
        let canceled = AtomicBool::new(true);
        fs::create_dir(old.parent().unwrap()).unwrap();
        fs::write(&old, ORIGINAL).unwrap();
        for (pin, cancel) in [
            (pin(vec![1, 2]), &running),
            (pin(vec![2, 1]), &running),
            (pin(vec![1, 2]), &canceled),
        ] {
            assert!(prove_with(&old, &candidate, &pin, cancel, |_, _| {
                panic!("an inadmissible request reached the byte read")
            })
            .is_err());
        }
        assert_eq!(fs::read(&old).unwrap(), ORIGINAL);
        assert_eq!(fs::read(&candidate).unwrap(), ORIGINAL);
        fs::remove_file(&old).unwrap();
        assert!(prove_with(&old, &old, &pin(vec![1, 2]), &running, |_, _| {
            panic!("the same locator reached the byte read")
        })
        .is_err());
        assert!(
            prove_with(&old, &candidate, &pin(vec![2, 1]), &running, |_, _| {
                panic!("invalid membership reached the byte read")
            })
            .is_err()
        );
        assert!(
            prove_with(&old, &candidate, &pin(vec![1, 2]), &canceled, |_, _| {
                panic!("pre-cancel reached the byte read")
            })
            .is_err()
        );
    }

    #[test]
    fn same_size_wrong_bytes_refused_without_modifying_original_or_candidate() {
        let (_keep, old, candidate) = fixture();
        let mut wrong = ORIGINAL.to_vec();
        wrong[7] ^= 0x80;
        fs::write(&candidate, &wrong).unwrap();
        let error = prove_relink_group_candidate(
            &old,
            &candidate,
            &pin(vec![1, 2, 3]),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("SHA-256"));
        assert_eq!(fs::read(&candidate).unwrap(), wrong);
        require_missing_original(&old).unwrap();
    }

    #[test]
    fn old_reappearance_and_stale_candidate_are_refused_after_actual_read() {
        let (keep, old, candidate) = fixture();
        let running = AtomicBool::new(false);
        let pin = pin(vec![2, 18]);
        let returned = prove_with(&old, &candidate, &pin, &running, |path, cancel| {
            let proof = measure_relink_source(path, cancel)?;
            fs::create_dir(old.parent().unwrap())?;
            fs::write(&old, ORIGINAL)?;
            Ok(proof)
        })
        .unwrap_err();
        assert!(returned.to_string().contains("Старый путь существует"));
        assert_eq!(fs::read(&old).unwrap(), ORIGINAL);
        fs::remove_file(&old).unwrap();

        let stash = keep.path().join("держатель до замены.mov");
        let stale = prove_with(&old, &candidate, &pin, &running, |path, cancel| {
            let proof = measure_relink_source(path, cancel)?;
            fs::rename(path, &stash)?;
            fs::copy(&stash, path)?;
            Ok(proof)
        })
        .unwrap_err();
        assert!(stale.to_string().contains("изменился"));
        assert_eq!(fs::read(&candidate).unwrap(), ORIGINAL);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_broken_old_symlink_or_aliased_candidate() {
        let (keep, old, candidate) = fixture();
        let running = AtomicBool::new(false);
        let pin = pin(vec![1, 2]);
        fs::create_dir(old.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(keep.path().join("missing.mov"), &old).unwrap();
        assert!(prove_with(&old, &candidate, &pin, &running, |_, _| {
            panic!("a broken old symlink may not bypass absence")
        })
        .is_err());
        fs::remove_file(&old).unwrap();
        let link = keep.path().join("link.mov");
        std::os::unix::fs::symlink(&candidate, &link).unwrap();
        assert!(prove_relink_group_candidate(&old, &link, &pin, &running).is_err());
        fs::remove_file(&link).unwrap();
        fs::hard_link(&candidate, &link).unwrap();
        assert!(prove_relink_group_candidate(&old, &link, &pin, &running).is_err());
    }
}
