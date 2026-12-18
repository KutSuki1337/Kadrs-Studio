use kadrs::branches::{BranchStore, Revision, RevisionId, MAX_REVISIONS};
use kadrs::branches_compare::{MergeKey, MergePlan};
use kadrs::caption_model::CaptionText;
use kadrs::model::Media;
use kadrs::timeline::Timeline;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Barrier;

struct Fixture {
    _home: tempfile::TempDir,
    project: PathBuf,
    media: PathBuf,
    store: BranchStore,
    base: Timeline,
    current: Timeline,
    incoming: Timeline,
    left: u64,
    right: u64,
    base_rev: Revision,
    incoming_rev: Revision,
}

const ASSET: &[u8] = b"not-decodable--KADRS_ASSET_SENTINEL";

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("Игра.kadrs");
        let media = home.path().join("Сцена.mkv");
        fs::write(&media, ASSET).unwrap();
        let mut base = Timeline::default();
        let asset = Media {
            path: media.clone(),
            duration_ms: 2_500,
            has_audio: true,
        };
        let left = base.append_video(asset.clone()).unwrap();
        let right = base.append_video(asset).unwrap();
        base.save(&project).unwrap();

        let mut current = base.clone();
        current.base.clips[1].volume = 0.8;
        current
            .add_caption(CaptionText {
                start_ms: 300,
                end_ms: 800,
                text: "Сохранить текущий монтаж".into(),
            })
            .unwrap();
        let mut incoming = base.clone();
        incoming.base.clips[0].volume = 0.25;

        let store = BranchStore::for_project(&project).unwrap();
        let base_rev = store.snapshot("Общая база", &base).unwrap();
        let incoming_rev = store.snapshot("Другая ветка", &incoming).unwrap();
        Self {
            _home: home,
            project,
            media,
            store,
            base,
            current,
            incoming,
            left,
            right,
            base_rev,
            incoming_rev,
        }
    }

    fn revision_path(&self, id: RevisionId) -> PathBuf {
        self.store
            .directory()
            .join(format!("revision-{:04}.kbranch", id.get()))
    }

    fn prepare(&self) -> kadrs::branches::PreparedMerge {
        self.store
            .prepare_selective_merge(Some(self.base_rev.id), self.incoming_rev.id, &self.current)
            .unwrap()
    }

    fn key(&self) -> MergeKey {
        MergeKey::ClipVolume(self.left)
    }

    fn bytes(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        directory_bytes(self.store.directory())
    }
}

fn directory_bytes(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let item = entry.unwrap();
            (
                PathBuf::from(item.file_name()),
                fs::read(item.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn public_commit_is_append_only_preserves_current_unselected_items_and_returns_safe_undo() {
    let f = Fixture::new();
    let main = fs::read(&f.project).unwrap();
    let source_bytes = fs::read(&f.media).unwrap();
    let current = f.current.clone();
    let original = f.bytes();
    let prepared = f.prepare();
    assert_eq!(f.bytes(), original, "comparison must be read only");
    assert_eq!(prepared.base.as_ref(), Some(&f.base_rev));
    assert_eq!(prepared.incoming, f.incoming_rev);

    // Independent append does not invalidate these exact revision materials.
    let other = f.store.snapshot("Independent", &f.base).unwrap();
    let before_commit = f.bytes();
    let merged = f
        .store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap();
    let mut expected = current.clone();
    expected.base.clips[0].volume = f.incoming.base.clips[0].volume;
    assert_eq!(merged.timeline, expected);
    assert_eq!(f.current, current);
    assert_eq!(
        merged.safety_revision.name,
        format!("Before merge #{}", f.incoming_rev.id.get())
    );
    assert_eq!(merged.safety_revision.id.get(), other.id.get() + 1);
    assert_eq!(f.store.load(merged.safety_revision.id).unwrap().1, current);
    let after_commit = f.bytes();
    assert_eq!(after_commit.len(), before_commit.len() + 1);
    for (name, bytes) in before_commit {
        assert_eq!(after_commit.get(&name), Some(&bytes));
    }
    assert!(after_commit
        .keys()
        .all(|p| p.extension().unwrap() == "kbranch"));
    assert!(after_commit
        .values()
        .all(|bytes| !bytes.windows(ASSET.len()).any(|x| x == ASSET)));
    assert_eq!(fs::read(&f.project).unwrap(), main);
    assert_eq!(fs::read(&f.media).unwrap(), source_bytes);
    assert_eq!(
        fs::read_dir(f.project.parent().unwrap()).unwrap().count(),
        3
    );

    // Neither adoption of the new edit nor a retried old message can
    // double-publish the same comparison, including via its clone.
    assert!(f
        .store
        .commit_selective_merge(&prepared.clone(), &current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("already committed"));
    assert!(f
        .store
        .commit_selective_merge(&prepared, &merged.timeline, &[f.key()])
        .is_err());
    assert_eq!(f.bytes(), after_commit);
}

#[test]
fn no_base_wrong_plan_bad_selection_conflict_and_stale_current_never_append() {
    let f = Fixture::new();
    let original = f.bytes();
    assert!(f
        .store
        .prepare_selective_merge(Some(f.incoming_rev.id), f.incoming_rev.id, &f.current)
        .is_err());
    let comparison = f
        .store
        .prepare_selective_merge(None, f.incoming_rev.id, &f.current)
        .unwrap();
    assert!(comparison.base.is_none());
    assert!(f
        .store
        .commit_selective_merge(&comparison, &f.current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("explicit base"));

    let prepared = f.prepare();
    for selection in [
        vec![],
        vec![f.key(), f.key()],
        vec![MergeKey::ClipVolume(f.right)],
        vec![MergeKey::ClipVolume(u64::MAX)],
    ] {
        assert!(f
            .store
            .commit_selective_merge(&prepared, &f.current, &selection)
            .is_err());
    }
    let mut public = prepared.clone();
    public.plan = MergePlan::compare(Some(&f.base), &f.current, &f.base).unwrap();
    assert!(f
        .store
        .commit_selective_merge(&public, &f.current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("plan changed"));
    let mut public = prepared.clone();
    public.incoming.name = "not the same revision".to_owned();
    assert!(f
        .store
        .commit_selective_merge(&public, &f.current, &[f.key()])
        .is_err());

    let mut stale = f.current.clone();
    stale.captions_visible = !stale.captions_visible;
    assert!(f
        .store
        .commit_selective_merge(&prepared, &stale, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("Current edit changed"));
    let mut conflicted = f.current.clone();
    conflicted.base.clips[0].volume = 0.65;
    let conflict = f
        .store
        .prepare_selective_merge(Some(f.base_rev.id), f.incoming_rev.id, &conflicted)
        .unwrap();
    assert!(f
        .store
        .commit_selective_merge(&conflict, &conflicted, &[f.key()])
        .is_err());
    assert_eq!(f.bytes(), original);
    // Previous failures must not consume the still-valid comparison.
    f.store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap();
}

#[test]
fn revision_content_and_path_identity_detect_semantically_identical_replacements() {
    let f = Fixture::new();
    let main = fs::read(&f.project).unwrap();
    let prepared = f.prepare();
    let base_path = f.revision_path(f.base_rev.id);
    let mut data = fs::read(&base_path).unwrap();
    data.push(b' '); // Valid JSON and the same resolved timeline, but different material.
    fs::write(&base_path, &data).unwrap();
    assert_eq!(f.store.load(f.base_rev.id).unwrap().1, f.base);
    let tampered = f.bytes();
    assert!(f
        .store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("changed"));
    assert_eq!(f.bytes(), tampered);

    let prepared = f.prepare();
    let incoming = f.revision_path(f.incoming_rev.id);
    let contents = fs::read(&incoming).unwrap();
    let replacement = tempfile::NamedTempFile::new_in(f.store.directory()).unwrap();
    fs::write(replacement.path(), &contents).unwrap();
    replacement.persist(&incoming).unwrap();
    let before = f.bytes();
    assert_eq!(
        before, tampered,
        "the replacement copies exact material bytes"
    );
    assert!(f
        .store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("changed"));
    assert_eq!(f.bytes(), before);
    assert_eq!(fs::read(&f.project).unwrap(), main);
    assert_eq!(fs::read(&f.media).unwrap(), ASSET);
}

#[test]
fn stale_main_file_and_different_project_or_sidecar_cannot_receive_the_commit() {
    let f = Fixture::new();
    let prepared = f.prepare();
    let other_project = f.project.with_file_name("Another.kadrs");
    fs::copy(&f.project, &other_project).unwrap();
    let other_store = BranchStore::for_project(&other_project).unwrap();
    assert!(other_store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("different project"));
    assert!(!other_store.directory().exists());

    // Changing the project via atomically saving exactly the same document
    // is still a new binding, even though its pathname and timeline coincide.
    f.base.save(&f.project).unwrap();
    let original = f.bytes();
    assert!(f
        .store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("folder changed"));
    assert_eq!(f.bytes(), original);

    let prepared = f.prepare();
    let old = f.project.with_file_name("old-sidecar");
    fs::rename(f.store.directory(), &old).unwrap();
    fs::create_dir(f.store.directory()).unwrap();
    for (file, bytes) in &original {
        fs::write(f.store.directory().join(file), bytes).unwrap();
    }
    assert!(f
        .store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap_err()
        .to_string()
        .contains("folder changed"));
    assert_eq!(f.bytes(), original);
    assert_eq!(directory_bytes(&old), original);
}

#[test]
fn full_namespace_never_overwrites_or_leaves_pending_files() {
    let f = Fixture::new();
    let prepared = f.prepare();
    let marker = f.revision_path(RevisionId::new(MAX_REVISIONS).unwrap());
    fs::write(&marker, b"unrelated occupied maximum ID").unwrap();
    let state = f.bytes();
    let error = f
        .store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap_err();
    assert!(format!("{error:#}").contains("not checkpointed"));
    assert!(format!("{error:#}").contains("limit"));
    assert_eq!(f.bytes(), state);
    assert_eq!(fs::read(&marker).unwrap(), b"unrelated occupied maximum ID");
    assert_eq!(fs::read(&f.media).unwrap(), ASSET);
}

#[cfg(unix)]
#[test]
fn replaced_branch_link_is_rejected_without_touching_its_target() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let prepared = f.prepare();
    let incoming = f.revision_path(f.incoming_rev.id);
    let moved = incoming.with_extension("immutable-target");
    let bytes = fs::read(&incoming).unwrap();
    fs::rename(&incoming, &moved).unwrap();
    symlink(&moved, &incoming).unwrap();
    let count = fs::read_dir(f.store.directory()).unwrap().count();
    let err = f
        .store
        .commit_selective_merge(&prepared, &f.current, &[f.key()])
        .unwrap_err();
    assert!(format!("{err:#}").contains("not a link"));
    assert_eq!(fs::read_dir(f.store.directory()).unwrap().count(), count);
    assert!(fs::symlink_metadata(&incoming)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(moved).unwrap(), bytes);
}

#[test]
fn prepared_clones_cannot_both_publish_under_concurrent_pressure() {
    let f = Fixture::new();
    let a = f.prepare();
    let b = a.clone();
    let barrier = Barrier::new(2);
    let run = |prepared: &kadrs::branches::PreparedMerge| {
        barrier.wait();
        f.store
            .commit_selective_merge(prepared, &f.current, &[f.key()])
    };
    let result = std::thread::scope(|scope| {
        let x = scope.spawn(|| run(&a));
        let y = scope.spawn(|| run(&b));
        [x.join().unwrap(), y.join().unwrap()]
    });
    let count = result.iter().filter(|x| x.is_ok()).count();
    assert_eq!(count, 1, "{result:?}");
    assert_eq!(f.bytes().len(), 3);
}
