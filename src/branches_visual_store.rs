//! Read-only identity of two explicitly saved ordinary sibling revisions.
//! This payload has no merge capability and never takes a live Timeline.

#[cfg(not(unix))]
use super::open_regular;
#[cfg(unix)]
use super::{regular, FileSeal, FileStamp};
use super::{BranchStore, ConfirmedChild, Revision, RevisionId, RevisionMaterial, StoreSeal};
use crate::timeline::Timeline;
use anyhow::{ensure, Context, Result};
use std::fmt;

/// Two ordered checked revision snapshots tied to the exact saved project
/// and its existing companion. File evidence is local and current, not
/// a proof of which media bytes existed when either revision was saved.
pub struct PreparedBranchVisualPair {
    store: StoreSeal,
    project_digest: String,
    parent: RevisionMaterial,
    children: [ConfirmedChild; 2],
}

impl fmt::Debug for PreparedBranchVisualPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedBranchVisualPair")
            .field("revisions", &self.revisions())
            .finish_non_exhaustive()
    }
}

impl PreparedBranchVisualPair {
    pub fn revisions(&self) -> [&Revision; 2] {
        self.children.each_ref().map(|child| &child.revision)
    }

    pub(crate) fn timelines(&self) -> [&Timeline; 2] {
        self.children.each_ref().map(|child| &child.timeline)
    }

    /// Recheck the named project, companion, parent and child identities.
    /// On Unix the UI poll never opens a current path: use lstat and the
    /// existing held handles. An unrelated append does not change the
    /// identity that we retain for the companion directory.
    pub fn revalidate_identity(&self, store: &BranchStore) -> Result<()> {
        self.check_store_identity(store)?;
        for material in self.materials() {
            let path = store.dir.join(material.id.basename());
            #[cfg(unix)]
            require_named_file(&path, &material.seal).with_context(|| {
                format!(
                    "Saved revision #{} changed after frame comparison; select it again",
                    material.id.get()
                )
            })?;
            #[cfg(not(unix))]
            {
                let (_, fresh) = open_regular(&path).with_context(|| {
                    format!(
                        "Cannot identify saved revision #{} for frame comparison",
                        material.id.get()
                    )
                })?;
                ensure!(
                    material.seal == fresh,
                    "Saved revision #{} changed after frame comparison; select it again",
                    material.id.get()
                );
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn check_store_identity(&self, store: &BranchStore) -> Result<()> {
        ensure!(
            store.project.as_os_str() == self.store.project.as_os_str()
                && store.dir.as_os_str() == self.store.directory.as_os_str(),
            "Frame comparison belongs to a different project or branch store"
        );
        let named_dir = std::fs::symlink_metadata(&store.dir)?;
        let held_dir = self.store.branch_folder.as_file().metadata()?;
        ensure!(
            named_dir.is_dir() && held_dir.is_dir() && same_inode(&named_dir, &held_dir),
            "Saved branch folder does not match the frame comparison"
        );
        // Directory stamps intentionally may change (e.g. new revisions).
        require_named_file(&store.project, &self.store.project_file)
            .context("Saved project does not match the frame comparison")
    }

    #[cfg(not(unix))]
    fn check_store_identity(&self, store: &BranchStore) -> Result<()> {
        self.store
            .verify(store)
            .context("Saved project or branch folder does not match the frame comparison")
    }

    /// Worker-only exact recheck of all four named files. Keep the bounded
    /// saved bytes, not just decoded equality or the selected numeric IDs.
    pub(crate) fn revalidate_exact(&self, store: &BranchStore) -> Result<()> {
        self.revalidate_identity(store)?;
        self.store
            .verify_project_digest(store, &self.project_digest)
            .context("Saved project bytes no longer match the frame comparison")?;
        for material in self.materials() {
            material.verify(store).with_context(|| {
                format!(
                    "Saved revision #{} bytes no longer match the frame comparison",
                    material.id.get()
                )
            })?;
        }
        self.revalidate_identity(store)
    }

    fn materials(&self) -> [&RevisionMaterial; 3] {
        [
            &self.parent,
            &self.children[0].material,
            &self.children[1].material,
        ]
    }
}

#[cfg(unix)]
fn same_inode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(unix)]
fn require_named_file(path: &std::path::Path, old: &FileSeal) -> Result<()> {
    let named = std::fs::symlink_metadata(path)?;
    let held = old.file.as_file().metadata()?;
    ensure!(
        regular(&named)
            && regular(&held)
            && same_inode(&named, &held)
            && FileStamp::read(&named)? == old.stamp
            && FileStamp::read(&held)? == old.stamp,
        "Expected the same regular file and captured metadata"
    );
    Ok(())
}

impl BranchStore {
    /// Resolve two explicitly selected v2 ordinary children of the same
    /// verified immediate parent. Neither the live edit nor any write
    /// or history transaction participates.
    pub fn prepare_visual_pair(
        &self,
        left: RevisionId,
        right: RevisionId,
    ) -> Result<PreparedBranchVisualPair> {
        ensure!(
            left != right,
            "Choose two distinct saved child revisions for frame comparison"
        );
        let store = StoreSeal::read(self)?;
        let project_digest = store.project_digest(self)?;
        let left = self
            .read_confirmed_child(left)
            .context("Cannot open saved child revision A")?;
        let right = self
            .read_confirmed_child(right)
            .context("Cannot open saved child revision B")?;
        ensure!(
            left.anchor == right.anchor,
            "Choose saved children of the same confirmed immediate parent"
        );
        let parent_id = left.anchor.check(left.revision.id)?;
        let (_, parent_timeline, parent) = self
            .read_merge_revision(parent_id)
            .context("Cannot open the saved common parent for frame comparison")?;
        // Never accept a display parent ID or two matching self-declared
        // hashes alone. Bind to the actual original parent material and use
        // the existing ordinary-child checks, independently for both sides.
        Self::check_sibling_edits(&parent_timeline, &parent, &left, &right)
            .context("Cannot compare these saved revisions as ordinary siblings")?;
        let pair = PreparedBranchVisualPair {
            store,
            project_digest,
            parent,
            children: [left, right],
        };
        pair.revalidate_exact(self)?;
        Ok(pair)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{grade::ColorGrade, model::Media};
    use std::{fs, path::PathBuf};

    struct Fixture {
        _home: tempfile::TempDir,
        path: PathBuf,
        store: BranchStore,
        base: Timeline,
        a: Timeline,
        b: Timeline,
        live: Timeline,
        parent: Revision,
        left: Revision,
        right: Revision,
    }

    fn fixture() -> Result<Fixture> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("Edit A.kadrs");
        let media = home.path().join("shared original.mp4");
        // This store-only test neither claims nor needs physical video.
        fs::write(&media, b"immutable original sentinel")?;
        let mut base = Timeline::default();
        base.base.width = 160;
        base.base.height = 96;
        base.base.fps = 24;
        let id = base.append_video(Media {
            path: media,
            duration_ms: 2_000,
            has_audio: false,
        })?;
        base.base.trim(0, 250, 1_750)?;
        let edit = |brightness| -> Result<Timeline> {
            let mut t = base.clone();
            t.set_color_grade(
                id,
                ColorGrade {
                    brightness,
                    ..ColorGrade::default()
                },
            )?;
            Ok(t)
        };
        let a = edit(-0.15)?;
        let b = edit(0.10)?;
        let live = edit(0.25)?;
        // The saved primary project is itself a third edit; neither pair
        // member is reconstructed from it, or even needs the live draft.
        live.save(&path)?;
        let store = BranchStore::for_project(&path)?;
        let parent = store.snapshot("Common parent", &base)?;
        let left = store.snapshot_child("A dark", &a, parent.id)?;
        let right = store.snapshot_child("B warm", &b, parent.id)?;
        Ok(Fixture {
            _home: home,
            path,
            store,
            base,
            a,
            b,
            live,
            parent,
            left,
            right,
        })
    }

    fn revision_path(s: &Fixture, r: &Revision) -> PathBuf {
        s.store.directory().join(r.id.basename())
    }

    #[test]
    fn stored_order_is_explicit_live_edit_is_independent_and_append_is_not_stale() -> Result<()> {
        let s = fixture()?;
        let paths = [
            s.path.clone(),
            revision_path(&s, &s.parent),
            revision_path(&s, &s.left),
            revision_path(&s, &s.right),
            s.base.base.clips[0].media.path.clone(),
        ];
        let bytes = paths
            .iter()
            .map(fs::read)
            .collect::<std::io::Result<Vec<_>>>()?;
        let pair = s.store.prepare_visual_pair(s.left.id, s.right.id)?;
        assert_eq!(pair.revisions(), [&s.left, &s.right]);
        assert_eq!(pair.timelines(), [&s.a, &s.b]);
        let reversed = s.store.prepare_visual_pair(s.right.id, s.left.id)?;
        assert_eq!(reversed.revisions(), [&s.right, &s.left]);
        assert_eq!(reversed.timelines(), [&s.b, &s.a]);
        assert_eq!(Timeline::load(&s.path)?, s.live);
        assert_ne!(s.live, s.a);
        assert_ne!(s.live, s.b);
        assert_eq!(s.store.list()?.len(), 3); // No restore or safety checkpoint.

        // A separate child with byte-equivalent *edit data* is legal.
        let same = s
            .store
            .snapshot_child("Same edit in another saved row", &s.a, s.parent.id)?;
        let equal = s.store.prepare_visual_pair(s.left.id, same.id)?;
        assert_eq!(equal.timelines(), [&s.a, &s.a]);
        pair.revalidate_identity(&s.store)?;
        pair.revalidate_exact(&s.store)?;
        let now = paths
            .iter()
            .map(fs::read)
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(now, bytes);
        Ok(())
    }

    #[test]
    fn same_folder_same_bytes_other_named_project_cannot_revalidate() -> Result<()> {
        let s = fixture()?;
        let pair = s.store.prepare_visual_pair(s.left.id, s.right.id)?;
        let other_path = s.path.with_file_name("Edit B.kadrs");
        fs::copy(&s.path, &other_path)?;
        let other = BranchStore::for_project(&other_path)?;
        fs::create_dir(other.directory())?;
        for entry in fs::read_dir(s.store.directory())? {
            let entry = entry?;
            fs::copy(entry.path(), other.directory().join(entry.file_name()))?;
        }
        // Identical filenames/IDs and branch bytes can be checked locally
        // under a different saved namespace, but never by A's receipt.
        let foreign = other.prepare_visual_pair(s.left.id, s.right.id)?;
        assert_eq!(foreign.timelines(), pair.timelines());
        assert_eq!(foreign.revisions(), pair.revisions());
        assert!(pair.revalidate_identity(&other).is_err());
        assert!(pair.revalidate_exact(&other).is_err());
        foreign.revalidate_exact(&other)?;
        Ok(())
    }

    #[test]
    fn stale_even_when_parent_child_or_project_replacement_has_identical_bytes() -> Result<()> {
        for replaced in 0..4 {
            let s = fixture()?;
            let pair = s.store.prepare_visual_pair(s.left.id, s.right.id)?;
            let target = match replaced {
                0 => revision_path(&s, &s.parent),
                1 => revision_path(&s, &s.left),
                2 => revision_path(&s, &s.right),
                _ => s.path.clone(),
            };
            let original = fs::read(&target)?;
            let backup = s.path.with_file_name("retained old inode");
            fs::rename(&target, &backup)?;
            fs::write(&target, &original)?;
            assert_eq!(fs::read(&target)?, original);
            assert!(
                pair.revalidate_identity(&s.store).is_err(),
                "file {replaced}"
            );
            assert!(pair.revalidate_exact(&s.store).is_err(), "file {replaced}");
            assert_eq!(fs::read(&backup)?, original);
            assert_eq!(s.store.list()?.len(), 3);
        }
        Ok(())
    }

    #[test]
    fn distinct_ordinary_children_need_one_real_matching_parent() -> Result<()> {
        let s = fixture()?;
        assert!(s.store.prepare_visual_pair(s.left.id, s.left.id).is_err());
        assert!(s
            .store
            .prepare_visual_pair(s.parent.id, s.right.id)
            .is_err()); // Plain v1.
        assert!(s
            .store
            .prepare_visual_pair(s.left.id, RevisionId::new(48).unwrap())
            .is_err());
        let other_parent = s.store.snapshot("Independent parent", &s.base)?;
        let other_child = s
            .store
            .snapshot_child("Other child", &s.b, other_parent.id)?;
        let error = s
            .store
            .prepare_visual_pair(s.left.id, other_child.id)
            .unwrap_err();
        assert!(format!("{error:#}").contains("same confirmed immediate parent"));

        // Two matching but false attestations still do not identify the
        // actual stored parent. The revision formats themselves stay valid.
        for r in [&s.left, &s.right] {
            let path = revision_path(&s, r);
            let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
            file["parent"]["sha256"] = "0".repeat(64).into();
            fs::write(&path, serde_json::to_vec(&file)?)?;
            assert!(s.store.load(r.id).is_ok());
        }
        let error = s
            .store
            .prepare_visual_pair(s.left.id, s.right.id)
            .unwrap_err();
        assert!(format!("{error:#}").contains("parent claim does not match the saved parent bytes"));
        assert_eq!(s.store.list()?.len(), 5);
        Ok(())
    }

    #[test]
    fn exact_parent_does_not_authorize_an_unsupported_saved_child() -> Result<()> {
        let s = fixture()?;
        let path = revision_path(&s, &s.right);
        let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        // Still a valid standalone branch with the exact real anchor, but
        // structural clip trim skips the permitted ordinary-child boundary.
        file["timeline"]["base"]["clips"][0]["in_ms"] = 500.into();
        file["duration_ms"] = 1_250.into();
        let bytes = serde_json::to_vec(&file)?;
        fs::write(&path, &bytes)?;
        assert!(s.store.load(s.right.id).is_ok());
        let error = s
            .store
            .prepare_visual_pair(s.left.id, s.right.id)
            .unwrap_err();
        assert!(format!("{error:#}").contains("not a supported child"));
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(s.store.list()?.len(), 3);
        Ok(())
    }
}
