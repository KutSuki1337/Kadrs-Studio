//! Local, immutable timeline revisions. The canonical project file is never written here.
use crate::branches_compare::{MergeChoice, MergeKey, MergePlan};
use crate::branches_echo_end::{EchoEndChoice, EchoEndReview};
use crate::branches_echo_end_source::EchoEndSourceWitness;
use crate::branches_impact_x::{ImpactXChoice, ImpactXReview};
use crate::branches_impact_x_source::ImpactXSourceWitness;
use crate::branches_native_slip::{NativeSlipChoice, NativeSlipReview};
use crate::branches_native_slip_source::NativeSlipSourceWitness;
use crate::branches_weight_mode::{WeightModeChoice, WeightModeReview};
use crate::branches_weight_mode_source::WeightModeSourceWitness;
use crate::catalog_assets::{sha256_hex, Sha256};
use crate::timeline::{resolve_path, Timeline, PROJECT_VERSION};
use anyhow::{bail, ensure, Context, Result};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, Metadata},
    io::{BufReader, BufWriter, ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

#[path = "branches_visual_store.rs"]
mod visual_store;
pub use visual_store::PreparedBranchVisualPair;

pub const BRANCH_VERSION: u32 = 1;
pub const ANCHORED_BRANCH_VERSION: u32 = 2;
pub const MAX_REVISIONS: u32 = 48;
pub const MAX_NAME_CHARS: usize = 64;
const MAX_REVISION_BYTES: u64 = 4 * 1024 * 1024;
// The whole saved project is sealed for confirmed workflows. This deliberately
// does not restrict the legacy snapshot or manual selective-merge pathways.
const MAX_CONFIRMED_PROJECT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RevisionId(u32);
impl RevisionId {
    pub fn new(value: u32) -> Option<Self> {
        (1..=MAX_REVISIONS).contains(&value).then_some(Self(value))
    }
    pub const fn get(self) -> u32 {
        self.0
    }
    fn basename(self) -> String {
        format!("revision-{:04}.kbranch", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub id: RevisionId,
    pub name: String,
    pub created_unix_seconds: u64,
    pub duration_ms: u64,
    /// Display metadata. An immediate common parent is confirmed from the
    /// private complete-byte attestation, not from this number alone.
    pub parent: Option<RevisionId>,
}

#[derive(Debug)]
pub struct RevisionRow {
    pub id: RevisionId,
    /// Broken / too-new revision files are listed as unavailable, not discarded.
    pub revision: Result<Revision>,
}

#[derive(Debug)]
pub struct Restored {
    pub revision: Revision,
    pub timeline: Timeline,
    /// The pre-switch edit was written before returning the restored timeline.
    pub safety_revision: Option<Revision>,
}

/// Read-only comparison bound to the exact store, live edit and branch files
/// seen during preparation. Public metadata and plan are for presentation;
/// changing either cannot change what gets committed.
#[derive(Clone, Debug)]
pub struct PreparedMerge {
    pub base: Option<Revision>,
    pub incoming: Revision,
    pub plan: MergePlan,
    state: Arc<MergeState>,
}

impl PreparedMerge {
    pub fn confirmed_current(&self) -> Option<&Revision> {
        match &self.state.mode {
            MergeMode::Selective => None,
            MergeMode::Confirmed { revision, .. } => Some(revision),
        }
    }
}

/// Dedicated Native Slip review. The store's evidence and the chosen clip
/// cannot be substituted, and clones share the single successful publication.
#[derive(Clone, Debug)]
pub struct PreparedNativeSlipMerge {
    state: Arc<NativeSlipMergeState>,
}

impl PreparedNativeSlipMerge {
    pub fn review(&self) -> &NativeSlipReview {
        &self.state.review
    }

    pub fn base(&self) -> &Revision {
        &self.state.base.0
    }

    pub fn current(&self) -> &Revision {
        &self.state.current.0
    }

    pub fn incoming(&self) -> &Revision {
        &self.state.incoming.0
    }
}

/// Dedicated Frame Echo endpoint review bound to the canonical saved project,
/// exact common parent and exact Current/Incoming v2 siblings. Clones share
/// the single successful publication, not a right to repeat a Take.
#[derive(Clone, Debug)]
pub struct PreparedEchoEndMerge {
    state: Arc<AnchoredSiblingState<EchoEndReview>>,
}

impl PreparedEchoEndMerge {
    pub fn review(&self) -> &EchoEndReview {
        &self.state.review
    }

    pub fn base(&self) -> &Revision {
        &self.state.base.0
    }

    pub fn current(&self) -> &Revision {
        &self.state.current.0
    }

    pub fn incoming(&self) -> &Revision {
        &self.state.incoming.0
    }
}

/// One signed Impact X value, bound to the canonical project and three
/// exact anchored branch files. Clones share single successful publication.
#[derive(Clone, Debug)]
pub struct PreparedImpactXMerge {
    state: Arc<AnchoredSiblingState<ImpactXReview>>,
}

impl PreparedImpactXMerge {
    pub fn review(&self) -> &ImpactXReview {
        &self.state.review
    }

    pub fn base(&self) -> &Revision {
        &self.state.base.0
    }

    pub fn current(&self) -> &Revision {
        &self.state.current.0
    }

    pub fn incoming(&self) -> &Revision {
        &self.state.incoming.0
    }
}

/// Dedicated Weight Combine review bound to the canonical saved project,
/// exact common parent and exact Current/Incoming v2 siblings. Clones share
/// the single successful publication, not a right to repeat a Take.
#[derive(Clone, Debug)]
pub struct PreparedWeightModeMerge {
    state: Arc<AnchoredSiblingState<WeightModeReview>>,
}

impl PreparedWeightModeMerge {
    pub fn review(&self) -> &WeightModeReview {
        &self.state.review
    }

    pub fn base(&self) -> &Revision {
        &self.state.base.0
    }

    pub fn current(&self) -> &Revision {
        &self.state.current.0
    }

    pub fn incoming(&self) -> &Revision {
        &self.state.incoming.0
    }
}

type NativeSlipMergeState = AnchoredSiblingState<NativeSlipReview>;

#[derive(Debug)]
struct AnchoredSiblingState<R> {
    store: StoreSeal,
    project_sha256: String,
    base: (Revision, RevisionMaterial),
    current: (Revision, RevisionMaterial),
    incoming: (Revision, RevisionMaterial),
    review: R,
    published: Mutex<bool>,
}

impl<R> AnchoredSiblingState<R> {
    /// Recheck the same complete local revision files, not just their IDs
    /// or deserialized properties. Unrelated appends don't stale a review.
    fn verify(&self, store: &BranchStore) -> Result<()> {
        self.store.verify(store)?;
        self.base.1.verify(store)?;
        self.current.1.verify(store)?;
        self.incoming.1.verify(store)?;
        self.store
            .verify_project_digest(store, &self.project_sha256)
    }
}

#[derive(Debug)]
pub struct Merged {
    pub timeline: Timeline,
    pub safety_revision: Revision,
}

#[derive(Debug)]
struct MergeState {
    store: StoreSeal,
    current: Timeline,
    base: Option<RevisionMaterial>,
    incoming: RevisionMaterial,
    mode: MergeMode,
    // Clones share a successful publication. An error never consumes a plan.
    published: Mutex<bool>,
}

#[derive(Debug)]
enum MergeMode {
    Selective,
    Confirmed {
        revision: Revision,
        material: RevisionMaterial,
        project_sha256: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParentAnchor {
    id: u32,
    #[serde(deserialize_with = "read_parent_sha256")]
    sha256: String,
}

fn read_parent_sha256<'de, D>(de: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Digest;
    impl serde::de::Visitor<'_> for Digest {
        type Value = String;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("64 ASCII lowercase SHA-256 hex characters")
        }
        fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<String, E> {
            if value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                Ok(value.to_owned())
            } else {
                Err(E::custom("Invalid lowercase branch parent SHA-256"))
            }
        }
    }
    de.deserialize_str(Digest)
}

impl ParentAnchor {
    fn check(&self, child: RevisionId) -> Result<RevisionId> {
        let parent = RevisionId::new(self.id).context("Invalid branch parent revision ID")?;
        ensure!(
            parent < child,
            "Branch parent must be a strictly older revision"
        );
        Ok(parent)
    }

    fn for_material(material: &RevisionMaterial) -> Self {
        Self {
            id: material.id.get(),
            sha256: sha256_hex(&material.bytes),
        }
    }
}

fn present_parent<'de, D>(de: D) -> std::result::Result<Option<ParentAnchor>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    ParentAnchor::deserialize(de).map(Some)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    version: u32,
    timeline_version: u32,
    id: u32,
    name: String,
    created_unix_seconds: u64,
    duration_ms: u64,
    #[serde(
        default,
        deserialize_with = "present_parent",
        skip_serializing_if = "Option::is_none"
    )]
    parent: Option<ParentAnchor>,
    timeline: T,
}

impl<T> Envelope<T> {
    fn check(&self, id: RevisionId) -> Result<()> {
        ensure!(
            matches!(self.version, BRANCH_VERSION | ANCHORED_BRANCH_VERSION),
            "Unsupported branch file version {} (supported: {BRANCH_VERSION}–{ANCHORED_BRANCH_VERSION})",
            self.version
        );
        match (self.version, &self.parent) {
            (BRANCH_VERSION, None) => {}
            (ANCHORED_BRANCH_VERSION, Some(anchor)) => {
                anchor.check(id)?;
            }
            (BRANCH_VERSION, Some(_)) => bail!("A v1 branch cannot claim a parent"),
            _ => bail!("An anchored branch requires a parent attestation"),
        }
        ensure!(
            (9..=PROJECT_VERSION).contains(&self.timeline_version),
            "Unsupported branch timeline version {} (supported: 9–{PROJECT_VERSION})",
            self.timeline_version
        );
        ensure!(
            self.id == id.get(),
            "Revision identity does not match its filename"
        );
        ensure!(
            valid_name(&self.name)? == self.name,
            "Invalid revision name"
        );
        Ok(())
    }

    fn revision(&self, id: RevisionId) -> Revision {
        Revision {
            id,
            name: self.name.clone(),
            created_unix_seconds: self.created_unix_seconds,
            duration_ms: self.duration_ms,
            parent: self.parent.as_ref().map(|anchor| RevisionId(anchor.id)),
        }
    }
}

/// A project's companion directory, e.g. Edit.kadrs.branches beside Edit.kadrs.
/// Every revision is a standalone bounded JSON file and contains only edit data and references.
#[derive(Clone, Debug)]
pub struct BranchStore {
    project: PathBuf,
    dir: PathBuf,
}

impl BranchStore {
    pub fn for_project(path: &Path) -> Result<Self> {
        let project = std::path::absolute(path).context("Invalid project location")?;
        let name = project
            .file_name()
            .context("Project path must name a file")?;
        let data = fs::symlink_metadata(&project)
            .context("Save the project file before making a branch")?;
        ensure!(
            regular(&data),
            "Branch project must be a regular file, not a link"
        );
        let mut dir_name = OsString::from(name);
        dir_name.push(".branches");
        let dir = project.with_file_name(dir_name);
        Ok(Self { project, dir })
    }
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn list(&self) -> Result<Vec<RevisionRow>> {
        if !self.directory_ready(false)? {
            return Ok(vec![]);
        }
        let mut rows = vec![];
        // A fixed namespace avoids directory scans over unrelated unbounded files.
        for value in (1..=MAX_REVISIONS).rev() {
            let id = RevisionId(value);
            let path = self.dir.join(id.basename());
            if inspect(&path)?.is_none() {
                continue;
            }
            rows.push(RevisionRow {
                id,
                revision: self
                    .read::<IgnoredAny>(&path, id)
                    .map(|file| file.revision(id))
                    .with_context(|| format!("Revision #{} is unavailable", id.get())),
            });
        }
        Ok(rows)
    }

    pub fn snapshot(&self, name: &str, timeline: &Timeline) -> Result<Revision> {
        self.snapshot_checked(name, timeline, true, || Ok(()))
    }

    /// AutoCut's analyzed-preview receipt is checked after temporary bytes
    /// have been synced and before each no-clobber publication attempt.
    pub(crate) fn snapshot_reviewed_autocut(
        &self,
        name: &str,
        timeline: &Timeline,
        before_publish: impl FnMut() -> Result<()>,
    ) -> Result<Revision> {
        self.snapshot_checked(name, timeline, true, before_publish)
    }

    /// Write an explicitly anchored immutable child. The selected parent is
    /// not modified, and a plain snapshot never chooses one implicitly.
    pub fn snapshot_child(
        &self,
        name: &str,
        timeline: &Timeline,
        parent: RevisionId,
    ) -> Result<Revision> {
        let store = StoreSeal::read(self)?;
        let project_digest = store.project_digest(self)?;
        let (_, base, material) = self
            .read_merge_revision(parent)
            .context("Cannot open the selected branch parent")?;
        MergePlan::compare(Some(&base), &base, timeline)?
            .check_supported_branch_child()
            .context("Cannot anchor this edit as a supported branch child")?;
        let anchor = ParentAnchor::for_material(&material);
        self.snapshot_anchored_checked(name, timeline, false, Some(anchor), || {
            store.verify_project_digest(self, &project_digest)?;
            material.verify(self)?;
            store.verify(self)
        })
    }

    /// Save an explicit immutable child for the dedicated Native Slip workflow.
    /// Like other v2 children this attests the parent BLOB, not the media;
    /// physical source evidence is required separately before a merge.
    pub fn snapshot_native_slip_child(
        &self,
        name: &str,
        timeline: &Timeline,
        parent: RevisionId,
        clip_id: u64,
    ) -> Result<Revision> {
        let store = StoreSeal::read(self)?;
        let project_digest = store.project_digest(self)?;
        let (_, base, material) = self
            .read_merge_revision(parent)
            .context("Cannot open the selected Native Slip parent")?;
        NativeSlipReview::validate_child(&base, timeline, clip_id)
            .context("Cannot anchor this edit as a Native Slip child")?;
        let anchor = ParentAnchor::for_material(&material);
        self.snapshot_anchored_checked(name, timeline, false, Some(anchor), || {
            material.verify(self)?;
            store.verify_project_digest(self, &project_digest)
        })
    }

    /// Review two explicit v2 siblings without writing anything. The whole
    /// saved Current must match live, even on fields outside the chosen clip.
    pub fn prepare_native_slip_sibling(
        &self,
        current_id: RevisionId,
        incoming_id: RevisionId,
        current: &Timeline,
        clip_id: u64,
    ) -> Result<PreparedNativeSlipMerge> {
        let store = StoreSeal::read(self)?;
        let project_sha256 = store.project_digest(self)?;
        let ((base, base_timeline, base_material), now, incoming) =
            self.read_anchored_siblings(current_id, incoming_id, "Native Slip")?;
        ensure!(
            exact_current(&now.timeline, current)?,
            "Live timeline differs from the selected saved Current child"
        );
        let review =
            NativeSlipReview::new(&base_timeline, &now.timeline, &incoming.timeline, clip_id)?;
        let state = NativeSlipMergeState {
            store,
            project_sha256,
            base: (base, base_material),
            current: (now.revision, now.material),
            incoming: (incoming.revision, incoming.material),
            review,
            published: Mutex::new(false),
        };
        state.verify(self)?;
        Ok(PreparedNativeSlipMerge {
            state: Arc::new(state),
        })
    }

    /// Check the frozen local inputs and decoder witness. On explicit Take
    /// exactly one regular pre-edit revision is published before returning a
    /// candidate; the caller alone can adopt it. Keep never writes a revision.
    pub fn commit_native_slip_sibling(
        &self,
        prepared: &PreparedNativeSlipMerge,
        current: &Timeline,
        choice: Option<NativeSlipChoice>,
        witness: &NativeSlipSourceWitness,
    ) -> Result<Option<Merged>> {
        let state = &prepared.state;
        let mut published = state
            .published
            .lock()
            .map_err(|_| anyhow::anyhow!("Cannot resume an interrupted Native Slip merge"))?;
        ensure!(
            !*published,
            "This prepared Native Slip merge was already committed"
        );
        state
            .store
            .verify_project_digest(self, &state.project_sha256)?;

        // Rebuild the candidate from freshly resolved, unchanged BLOBs. Drop
        // these temporary buffers before writing the safety revision.
        let timeline = {
            let ((base, parent, base_material), now, incoming) = self.read_anchored_siblings(
                state.current.0.id,
                state.incoming.0.id,
                "Native Slip",
            )?;
            ensure!(
                state.base.0 == base
                    && state.base.1 == base_material
                    && state.current.0 == now.revision
                    && state.current.1 == now.material
                    && state.incoming.0 == incoming.revision
                    && state.incoming.1 == incoming.material,
                "A Native Slip revision changed; prepare the merge again"
            );
            ensure!(
                exact_current(&now.timeline, current)?,
                "Live timeline differs from the reviewed Current child"
            );
            NativeSlipReview::new(
                &parent,
                &now.timeline,
                &incoming.timeline,
                state.review.clip_id(),
            )?
            .stage(current, choice)?
        };

        let Some(timeline) = timeline else {
            state.verify(self)?;
            witness.revalidate(&state.review)?;
            return Ok(None);
        };
        witness.revalidate(&state.review)?;
        let safety_revision = self
            .snapshot_checked(
                &format!("Before merge #{}", state.incoming.0.id.get()),
                current,
                false,
                || {
                    state.verify(self)?;
                    // Last check, after the private snapshot has been written
                    // and synced. Like ordinary siblings, this is a stale
                    // check, not a filesystem-wide transaction lock.
                    witness.revalidate(&state.review)
                },
            )
            .context("Current edit was not checkpointed; no Native Slip merge was applied")?;
        *published = true;
        Ok(Some(Merged {
            timeline,
            safety_revision,
        }))
    }

    /// Use the established v2 parent-byte attestation. The verified mode
    /// edit never updates the parent, child, main project or source files.
    pub fn snapshot_weight_mode_child(
        &self,
        name: &str,
        timeline: &Timeline,
        parent: RevisionId,
        left_id: u64,
    ) -> Result<Revision> {
        let store = StoreSeal::read(self)?;
        let project_digest = store.project_digest(self)?;
        let (parent_revision, base, material) = self
            .read_merge_revision(parent)
            .context("Cannot open the selected Weight Combine parent")?;
        ensure!(
            parent_revision.parent.is_none(),
            "Weight Combine requires an ordinary snapshot as the common parent"
        );
        WeightModeReview::validate_child(&base, timeline, left_id)
            .context("Cannot anchor this edit as a Weight Combine child")?;
        let anchor = ParentAnchor::for_material(&material);
        self.snapshot_anchored_checked(name, timeline, false, Some(anchor), || {
            material.verify(self)?;
            store.verify_project_digest(self, &project_digest)
        })
    }

    /// Review two explicit siblings without writing. Bind the review to the
    /// exact live Current and to all three immutable local revision files.
    pub fn prepare_weight_mode_sibling(
        &self,
        current_id: RevisionId,
        incoming_id: RevisionId,
        current: &Timeline,
        left_id: u64,
    ) -> Result<PreparedWeightModeMerge> {
        let store = StoreSeal::read(self)?;
        let project_sha256 = store.project_digest(self)?;
        let ((base, parent, base_material), now, incoming) =
            self.read_anchored_siblings(current_id, incoming_id, "Weight Combine")?;
        ensure!(
            base.parent.is_none(),
            "Weight Combine requires an ordinary snapshot as the common parent"
        );
        ensure!(
            exact_current(&now.timeline, current)?,
            "Live timeline differs from the selected saved Current child"
        );
        let review = WeightModeReview::new(&parent, &now.timeline, &incoming.timeline, left_id)?;
        let state = AnchoredSiblingState {
            store,
            project_sha256,
            base: (base, base_material),
            current: (now.revision, now.material),
            incoming: (incoming.revision, incoming.material),
            review,
            published: Mutex::new(false),
        };
        state.verify(self)?;
        Ok(PreparedWeightModeMerge {
            state: Arc::new(state),
        })
    }

    /// Commit one reviewed static mode. Keep, equal modes and an Incoming
    /// without a delta make no new revision. On Take the caller can adopt
    /// the candidate only after its exact pre-edit safety snapshot exists.
    pub fn commit_weight_mode_sibling(
        &self,
        prepared: &PreparedWeightModeMerge,
        current: &Timeline,
        choice: WeightModeChoice,
        witness: &WeightModeSourceWitness,
    ) -> Result<Option<Merged>> {
        let state = &prepared.state;
        let mut published = state
            .published
            .lock()
            .map_err(|_| anyhow::anyhow!("Cannot resume an interrupted Weight Combine merge"))?;
        ensure!(
            !*published,
            "This prepared Weight Combine merge was already committed"
        );
        state
            .store
            .verify_project_digest(self, &state.project_sha256)?;
        let timeline = {
            let ((base, parent, base_material), now, incoming) = self.read_anchored_siblings(
                state.current.0.id,
                state.incoming.0.id,
                "Weight Combine",
            )?;
            ensure!(
                base.parent.is_none()
                    && state.base.0 == base
                    && state.base.1 == base_material
                    && state.current.0 == now.revision
                    && state.current.1 == now.material
                    && state.incoming.0 == incoming.revision
                    && state.incoming.1 == incoming.material,
                "A Weight Combine revision changed; prepare the merge again"
            );
            ensure!(
                exact_current(&now.timeline, current)?,
                "Live timeline differs from the reviewed Current child"
            );
            let fresh = WeightModeReview::new(
                &parent,
                &now.timeline,
                &incoming.timeline,
                state.review.left_id(),
            )?;
            ensure!(
                fresh == state.review,
                "The reviewed Weight Combine edit changed; prepare the merge again"
            );
            fresh.stage(current, choice)?
        };
        let Some(timeline) = timeline else {
            state.verify(self)?;
            witness.revalidate(&state.review)?;
            return Ok(None);
        };
        witness.revalidate(&state.review)?;
        let safety_revision = self
            .snapshot_checked(
                &format!("Before merge #{}", state.incoming.0.id.get()),
                current,
                false,
                || {
                    state.verify(self)?;
                    // This is the final check after sync of the private
                    // stage, not a simultaneous cross-file transaction.
                    witness.revalidate(&state.review)
                },
            )
            .context("Current edit was not checkpointed; no Weight Combine merge was applied")?;
        *published = true;
        Ok(Some(Merged {
            timeline,
            safety_revision,
        }))
    }

    /// Anchor an explicit child that differs from its ordinary common
    /// snapshot by at most the selected Frame Echo ramp end key.
    pub fn snapshot_echo_end_child(
        &self,
        name: &str,
        timeline: &Timeline,
        parent: RevisionId,
        clip_id: u64,
    ) -> Result<Revision> {
        let store = StoreSeal::read(self)?;
        let project_digest = store.project_digest(self)?;
        let (parent_revision, base, material) = self
            .read_merge_revision(parent)
            .context("Cannot open the selected Frame Echo endpoint parent")?;
        ensure!(
            parent_revision.parent.is_none(),
            "Frame Echo endpoint requires an ordinary snapshot as the common parent"
        );
        EchoEndReview::validate_child(&base, timeline, clip_id)
            .context("Cannot anchor this edit as a Frame Echo endpoint child")?;
        let anchor = ParentAnchor::for_material(&material);
        self.snapshot_anchored_checked(name, timeline, false, Some(anchor), || {
            material.verify(self)?;
            store.verify_project_digest(self, &project_digest)
        })
    }

    /// Review two explicit siblings without writing. Bind the review to the
    /// exact live Current and to all three immutable local revision files.
    pub fn prepare_echo_end_sibling(
        &self,
        current_id: RevisionId,
        incoming_id: RevisionId,
        current: &Timeline,
        clip_id: u64,
    ) -> Result<PreparedEchoEndMerge> {
        let store = StoreSeal::read(self)?;
        let project_sha256 = store.project_digest(self)?;
        let ((base, parent, base_material), now, incoming) =
            self.read_anchored_siblings(current_id, incoming_id, "Frame Echo endpoint")?;
        ensure!(
            base.parent.is_none(),
            "Frame Echo endpoint requires an ordinary snapshot as the common parent"
        );
        ensure!(
            exact_current(&now.timeline, current)?,
            "Live timeline differs from the selected saved Current child"
        );
        let review = EchoEndReview::new(&parent, &now.timeline, &incoming.timeline, clip_id)?;
        let state = AnchoredSiblingState {
            store,
            project_sha256,
            base: (base, base_material),
            current: (now.revision, now.material),
            incoming: (incoming.revision, incoming.material),
            review,
            published: Mutex::new(false),
        };
        state.verify(self)?;
        Ok(PreparedEchoEndMerge {
            state: Arc::new(state),
        })
    }

    /// Commit one reviewed endpoint. Keep, equal endpoints and an Incoming
    /// without a delta make no new revision. Take returns the candidate only
    /// after the exact pre-edit safety snapshot exists; the caller adopts it
    /// as one history entry without modifying the saved canonical project.
    pub fn commit_echo_end_sibling(
        &self,
        prepared: &PreparedEchoEndMerge,
        current: &Timeline,
        choice: EchoEndChoice,
        witness: &EchoEndSourceWitness,
    ) -> Result<Option<Merged>> {
        let state = &prepared.state;
        let mut published = state
            .published
            .lock()
            .map_err(|_| anyhow::anyhow!("Cannot resume an interrupted Frame Echo endpoint merge"))?;
        ensure!(
            !*published,
            "This prepared Frame Echo endpoint merge was already committed"
        );
        state
            .store
            .verify_project_digest(self, &state.project_sha256)?;
        let timeline = {
            let ((base, parent, base_material), now, incoming) = self.read_anchored_siblings(
                state.current.0.id,
                state.incoming.0.id,
                "Frame Echo endpoint",
            )?;
            ensure!(
                base.parent.is_none()
                    && state.base.0 == base
                    && state.base.1 == base_material
                    && state.current.0 == now.revision
                    && state.current.1 == now.material
                    && state.incoming.0 == incoming.revision
                    && state.incoming.1 == incoming.material,
                "A Frame Echo endpoint revision changed; prepare the merge again"
            );
            ensure!(
                exact_current(&now.timeline, current)?,
                "Live timeline differs from the reviewed Current child"
            );
            let fresh = EchoEndReview::new(
                &parent,
                &now.timeline,
                &incoming.timeline,
                state.review.clip_id(),
            )?;
            ensure!(
                fresh == state.review,
                "The reviewed Frame Echo endpoint edit changed; prepare the merge again"
            );
            fresh.stage(current, choice)?
        };
        let Some(timeline) = timeline else {
            state.verify(self)?;
            witness.revalidate(&state.review)?;
            return Ok(None);
        };
        witness.revalidate(&state.review)?;
        let safety_revision = self
            .snapshot_checked(
                &format!("Before merge #{}", state.incoming.0.id.get()),
                current,
                false,
                || {
                    state.verify(self)?;
                    // This is the final check after sync of the private
                    // stage, not a simultaneous cross-file transaction.
                    witness.revalidate(&state.review)
                },
            )
            .context("Current edit was not checkpointed; no Frame Echo endpoint merge was applied")?;
        *published = true;
        Ok(Some(Merged {
            timeline,
            safety_revision,
        }))
    }

    /// Capture an explicit child of an ordinary snapshot. Only the signed
    /// magnitude of the same installed Impact X may differ, or no fields
    /// (so a user can attest the unchanged side of a three-way comparison).
    pub fn snapshot_impact_x_child(
        &self,
        name: &str,
        timeline: &Timeline,
        parent: RevisionId,
        clip_id: u64,
    ) -> Result<Revision> {
        let store = StoreSeal::read(self)?;
        let project_sha256 = store.project_digest(self)?;
        let (revision, base, material) = self
            .read_merge_revision(parent)
            .context("Cannot read the selected Impact X parent snapshot")?;
        ensure!(
            revision.parent.is_none(),
            "Impact X needs an ordinary snapshot as the immediate common parent"
        );
        ImpactXReview::validate_child(&base, timeline, clip_id)
            .context("Cannot save this edit as an Impact X child")?;
        let anchor = ParentAnchor::for_material(&material);
        self.snapshot_anchored_checked(name, timeline, false, Some(anchor), || {
            material.verify(self)?;
            store.verify_project_digest(self, &project_sha256)
        })
    }

    /// Prepare a detached comparison, without mutating the timeline or
    /// writing branch data. Hashes and held files, not names, prove lineage.
    pub fn prepare_impact_x_sibling(
        &self,
        current_id: RevisionId,
        incoming_id: RevisionId,
        current: &Timeline,
        clip_id: u64,
    ) -> Result<PreparedImpactXMerge> {
        let store = StoreSeal::read(self)?;
        let project_sha256 = store.project_digest(self)?;
        let ((revision, base, material), now, incoming) =
            self.read_anchored_siblings(current_id, incoming_id, "Impact X")?;
        ensure!(
            revision.parent.is_none(),
            "Impact X needs an ordinary snapshot as the immediate common parent"
        );
        ensure!(
            exact_current(&now.timeline, current)?,
            "Live edit differs from the selected saved Current child"
        );
        let review = ImpactXReview::new(&base, &now.timeline, &incoming.timeline, clip_id)?;
        let state = AnchoredSiblingState {
            store,
            project_sha256,
            base: (revision, material),
            current: (now.revision, now.material),
            incoming: (incoming.revision, incoming.material),
            review,
            published: Mutex::new(false),
        };
        state.verify(self)?;
        Ok(PreparedImpactXMerge {
            state: Arc::new(state),
        })
    }

    /// Commit only a reviewed, visibly different schedule from a true
    /// Incoming-only edit. Keep writes nothing. Any failed validation
    /// leaves the live caller's timeline and the canonical file untouched.
    pub fn commit_impact_x_sibling(
        &self,
        prepared: &PreparedImpactXMerge,
        current: &Timeline,
        choice: ImpactXChoice,
        witness: &ImpactXSourceWitness,
    ) -> Result<Option<Merged>> {
        let state = &prepared.state;
        let mut published = state
            .published
            .lock()
            .map_err(|_| anyhow::anyhow!("Cannot resume an interrupted Impact X merge"))?;
        ensure!(!*published, "This Impact X review was already committed");
        // Stage validates Exact Current even for Keep. Before staging, also
        // rule out a different project/store or edited branch envelopes.
        state.verify(self)?;
        let ((revision, base, material), now, incoming) =
            self.read_anchored_siblings(state.current.0.id, state.incoming.0.id, "Impact X")?;
        ensure!(
            revision.parent.is_none()
                && state.base.0 == revision
                && state.base.1 == material
                && state.current.0 == now.revision
                && state.current.1 == now.material
                && state.incoming.0 == incoming.revision
                && state.incoming.1 == incoming.material,
            "An Impact X revision changed; start a fresh review"
        );
        ensure!(
            exact_current(&now.timeline, current)?,
            "Live edit differs from the reviewed Current child"
        );
        let fresh = ImpactXReview::new(
            &base,
            &now.timeline,
            &incoming.timeline,
            state.review.clip_id(),
        )?;
        ensure!(
            fresh == state.review,
            "The Impact X comparison changed; review again"
        );
        let candidate = fresh.stage(current, choice)?;
        witness.revalidate(&fresh)?;
        let Some(timeline) = candidate else {
            state.verify(self)?;
            return Ok(None);
        };
        ensure!(
            witness.frame().is_some(),
            "Take requires a real Program A/B for the two reviewed Impact X values"
        );
        let safety_revision = self
            .snapshot_checked(
                &format!("Before merge #{}", state.incoming.0.id.get()),
                current,
                false,
                || {
                    state.verify(self)?;
                    // Final check after fsync of the private staged revision;
                    // not a simultaneous lock on the user-selected originals.
                    witness.revalidate(&fresh)
                },
            )
            .context("Current edit was not checkpointed; no Impact X merge was applied")?;
        *published = true;
        Ok(Some(Merged {
            timeline,
            safety_revision,
        }))
    }

    fn read_anchored_siblings(
        &self,
        current_id: RevisionId,
        incoming_id: RevisionId,
        workflow: &str,
    ) -> Result<(
        (Revision, Timeline, RevisionMaterial),
        ConfirmedChild,
        ConfirmedChild,
    )> {
        ensure!(
            current_id != incoming_id,
            "Choose two different saved branch children"
        );
        let current = self.read_confirmed_child(current_id)?;
        let incoming = self.read_confirmed_child(incoming_id)?;
        ensure!(
            current.anchor == incoming.anchor,
            "The selected {workflow} children do not attest the same immediate parent and bytes"
        );
        let parent = self
            .read_merge_revision(current.anchor.check(current_id)?)
            .with_context(|| {
                format!("Cannot verify the {workflow} children’s claimed common parent")
            })?;
        Self::check_sibling_anchor(&parent.2, &current, &incoming)?;
        Ok((parent, current, incoming))
    }

    fn snapshot_checked(
        &self,
        name: &str,
        timeline: &Timeline,
        create_directory: bool,
        before_publish: impl FnMut() -> Result<()>,
    ) -> Result<Revision> {
        self.snapshot_anchored_checked(name, timeline, create_directory, None, before_publish)
    }

    fn snapshot_anchored_checked(
        &self,
        name: &str,
        timeline: &Timeline,
        create_directory: bool,
        anchored: Option<ParentAnchor>,
        mut before_publish: impl FnMut() -> Result<()>,
    ) -> Result<Revision> {
        let name = valid_name(name)?;
        timeline
            .validate()
            .context("Cannot snapshot an invalid timeline")?;
        let mut stored = timeline.clone();
        let parent = self.project.parent().context("Project has no parent")?;
        for path in media_paths(&mut stored) {
            // PathBuf serializes separators natively. Relative content inside the
            // bundle is saved with '/' for relocation across Windows and Unix.
            if let Ok(rel) = path.strip_prefix(parent) {
                if rel.components().all(|c| matches!(c, Component::Normal(_))) {
                    let relative = rel
                        .components()
                        .map(|c| c.as_os_str().to_str().context("Media name must be UTF-8"))
                        .collect::<Result<Vec<_>>>()?
                        .join("/");
                    if !relative.is_empty() {
                        *path = PathBuf::from(relative);
                    }
                }
            }
        }

        ensure!(
            self.directory_ready(create_directory)?,
            "Branch storage no longer exists"
        );
        let duration_ms = timeline.duration_ms();
        let created_unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let first = (1..=MAX_REVISIONS)
            .rev()
            .find_map(
                |value| match inspect(&self.dir.join(RevisionId(value).basename())) {
                    Ok(Some(_)) => Some(Ok(value + 1)),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                },
            )
            .transpose()?
            .unwrap_or(1);
        for value in first..=MAX_REVISIONS {
            let id = RevisionId(value);
            if let Some(parent) = &anchored {
                parent.check(id)?;
            }
            let file = Envelope {
                version: if anchored.is_some() {
                    ANCHORED_BRANCH_VERSION
                } else {
                    BRANCH_VERSION
                },
                timeline_version: stored.project_schema_version(),
                id: id.get(),
                name: name.clone(),
                created_unix_seconds,
                duration_ms,
                parent: anchored.clone(),
                timeline: &stored,
            };
            let mut temp = tempfile::Builder::new()
                .prefix(".pending-")
                .tempfile_in(&self.dir)
                .context("Cannot stage the revision")?;
            {
                let mut out =
                    BufWriter::new(BoundedWriter::new(temp.as_file_mut(), MAX_REVISION_BYTES));
                serde_json::to_writer(&mut out, &file)
                    .context("Cannot serialize branch revision (4 MiB limit)")?;
                out.write_all(b"\n").context("Cannot finish revision")?;
                out.flush().context("Cannot flush branch revision")?;
            }
            temp.as_file()
                .sync_all()
                .context("Cannot sync the revision")?;
            before_publish()?;
            match temp.persist_noclobber(self.dir.join(id.basename())) {
                Ok(_) => {
                    // With a successful publication the operation has already
                    // committed. Failure to fsync a directory on some FS
                    // must not make the user retry a committed snapshot.
                    #[cfg(unix)]
                    let _ = File::open(&self.dir).and_then(|f| f.sync_all());
                    return Ok(file.revision(id));
                }
                Err(error) if error.error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.error).context("Cannot publish the revision"),
            }
        }
        bail!("This project has reached its limit of {MAX_REVISIONS} revisions; Save As starts a new revision collection")
    }

    pub fn load(&self, id: RevisionId) -> Result<(Revision, Timeline)> {
        ensure!(
            self.directory_ready(false)?,
            "Branch storage does not exist"
        );
        let file = self.read::<Timeline>(&self.dir.join(id.basename()), id)?;
        self.resolve_revision(id, file)
    }

    fn resolve_revision(
        &self,
        id: RevisionId,
        file: Envelope<Timeline>,
    ) -> Result<(Revision, Timeline)> {
        file.timeline.check_timeline_schema(file.timeline_version)?;
        let revision = file.revision(id);
        let mut timeline = file.timeline;
        let parent = self.project.parent().context("Project has no parent")?;
        for path in media_paths(&mut timeline) {
            ensure!(
                path.is_absolute()
                    || path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_))),
                "Portable branch media path must stay in the project folder"
            );
            resolve_path(parent, path)?;
        }
        timeline
            .validate()
            .context("Invalid timeline in branch revision")?;
        ensure!(
            timeline.duration_ms() == revision.duration_ms,
            "Stored revision duration does not match its timeline"
        );
        Ok((revision, timeline))
    }

    /// The editor is free to adopt this result as an undoable in-memory edit.
    /// No main project writes, and no state change if checkpointing fails.
    pub fn restore(&self, id: RevisionId, current: &Timeline) -> Result<Restored> {
        let (revision, timeline) = self.load(id)?;
        let safety_revision = if &timeline == current {
            None
        } else {
            Some(
                self.snapshot(&format!("Before restore #{}", id.get()), current)
                    .context("Current edit was not checkpointed; no timeline was changed")?,
            )
        };
        Ok(Restored {
            revision,
            timeline,
            safety_revision,
        })
    }

    /// Compare two branches against the current edit; a missing explicit
    /// base allows inspection only. No directories or files are created.
    pub fn prepare_selective_merge(
        &self,
        base: Option<RevisionId>,
        incoming: RevisionId,
        current: &Timeline,
    ) -> Result<PreparedMerge> {
        ensure!(
            base != Some(incoming),
            "Merge base and incoming revision must be different"
        );
        let store = StoreSeal::read(self)?;
        let (incoming, incoming_timeline, incoming_material) =
            self.read_merge_revision(incoming)?;
        let (base, base_timeline, base_material) = match base {
            Some(id) => {
                let (revision, timeline, material) = self.read_merge_revision(id)?;
                (Some(revision), Some(timeline), Some(material))
            }
            None => (None, None, None),
        };
        let plan = MergePlan::compare(base_timeline.as_ref(), current, &incoming_timeline)?;
        store.verify(self)?;
        Ok(PreparedMerge {
            base,
            incoming,
            plan,
            state: Arc::new(MergeState {
                store,
                current: current.clone(),
                base: base_material,
                incoming: incoming_material,
                mode: MergeMode::Selective,
                published: Mutex::new(false),
            }),
        })
    }

    /// Validate and build the merged candidate, then append its pre-edit
    /// safety snapshot. The caller adopts the returned timeline, not this
    /// store. Nothing infers ancestry or writes the main project or media.
    pub fn commit_selective_merge(
        &self,
        prepared: &PreparedMerge,
        current: &Timeline,
        selection: &[MergeKey],
    ) -> Result<Merged> {
        let state = &prepared.state;
        ensure!(
            matches!(&state.mode, MergeMode::Selective),
            "A confirmed sibling plan cannot use the manual selective-merge workflow"
        );
        let base_material = state
            .base
            .as_ref()
            .context("Select an explicit base revision before applying a merge")?;
        let mut published = state
            .published
            .lock()
            .map_err(|_| anyhow::anyhow!("Cannot resume an interrupted selective merge"))?;
        ensure!(!*published, "This prepared merge was already committed");
        ensure!(
            current == &state.current,
            "Current edit changed after comparison; prepare the merge again"
        );
        state.store.verify(self)?;
        let (base, base_timeline, fresh_base) = self
            .read_merge_revision(base_material.id)
            .context("Cannot reload the prepared merge base")?;
        let (incoming, incoming_timeline, fresh_incoming) = self
            .read_merge_revision(state.incoming.id)
            .context("Cannot reload the prepared incoming revision")?;
        ensure!(
            base_material == &fresh_base
                && state.incoming == fresh_incoming
                && prepared.base.as_ref() == Some(&base)
                && prepared.incoming == incoming,
            "A prepared revision changed; prepare the merge again"
        );

        let fresh = MergePlan::compare(Some(&base_timeline), current, &incoming_timeline)
            .context("Cannot verify the prepared merge plan")?;
        ensure!(
            fresh == prepared.plan,
            "Merge plan changed after comparison; prepare the merge again"
        );
        let timeline = fresh.apply(current, selection)?;
        timeline
            .validate()
            .context("Invalid selective merge candidate")?;

        let safety_revision = self
            .snapshot_checked(
                &format!("Before merge #{}", incoming.id.get()),
                current,
                false,
                || {
                    // The snapshot may have taken time to serialize/fsync.
                    // Check again immediately before atomic publication. In-
                    // process editing is serialized by the caller; this is a
                    // stale check, not a filesystem-wide transaction lock.
                    state.store.verify(self)?;
                    base_material.verify(self)?;
                    state.incoming.verify(self)?;
                    state.store.verify(self)
                },
            )
            .context("Current edit was not checkpointed; no merge was applied")?;
        *published = true;
        Ok(Merged {
            timeline,
            safety_revision,
        })
    }

    /// Confirm two distinct saved children of the same immediate parent.
    /// Both are revalidated against that parent's exact original bytes; live
    /// Current must be the same typed edit as the selected Current child.
    pub fn prepare_sibling_merge(
        &self,
        current_id: RevisionId,
        incoming_id: RevisionId,
        current: &Timeline,
    ) -> Result<PreparedMerge> {
        ensure!(
            current_id != incoming_id,
            "Choose two different saved branch children"
        );
        let store = StoreSeal::read(self)?;
        let project_sha256 = store.project_digest(self)?;
        let now = self.read_confirmed_child(current_id)?;
        let incoming = self.read_confirmed_child(incoming_id)?;
        ensure!(
            now.anchor == incoming.anchor,
            "The selected children do not attest the same immediate parent and bytes"
        );
        ensure!(
            exact_current(&now.timeline, current)?,
            "Live timeline differs from the selected saved Current child"
        );
        let parent_id = now.anchor.check(current_id)?;
        let (base, base_timeline, base_material) = self
            .read_merge_revision(parent_id)
            .context("Cannot verify the children’s claimed common parent")?;
        Self::check_sibling_edits(&base_timeline, &base_material, &now, &incoming)?;
        let plan = MergePlan::compare(Some(&base_timeline), current, &incoming.timeline)?;

        // Cross-check all exact BLOBs again after assembling the typed plan.
        store.verify_project_digest(self, &project_sha256)?;
        base_material.verify(self)?;
        now.material.verify(self)?;
        incoming.material.verify(self)?;
        store.verify(self)?;

        Ok(PreparedMerge {
            base: Some(base),
            incoming: incoming.revision,
            plan,
            state: Arc::new(MergeState {
                store,
                current: current.clone(),
                base: Some(base_material),
                incoming: incoming.material,
                mode: MergeMode::Confirmed {
                    revision: now.revision,
                    material: now.material,
                    project_sha256,
                },
                published: Mutex::new(false),
            }),
        })
    }

    /// Commit only a prepared confirmed siblings review. Successful commit
    /// publishes one ordinary v1 pre-merge snapshot before returning the
    /// candidate; the caller alone adopts it in memory as one edit.
    pub fn commit_sibling_merge(
        &self,
        prepared: &PreparedMerge,
        current: &Timeline,
        choices: &[(MergeKey, MergeChoice)],
    ) -> Result<Merged> {
        self.commit_sibling_merge_checked(prepared, current, choices, || Ok(()))
    }

    fn commit_sibling_merge_checked(
        &self,
        prepared: &PreparedMerge,
        current: &Timeline,
        choices: &[(MergeKey, MergeChoice)],
        mut publication_check: impl FnMut() -> Result<()>,
    ) -> Result<Merged> {
        let state = &prepared.state;
        let MergeMode::Confirmed {
            revision: reviewed_current,
            material,
            project_sha256,
        } = &state.mode
        else {
            bail!("A manual selective plan cannot use the confirmed sibling workflow");
        };
        let base_material = state
            .base
            .as_ref()
            .context("Confirmed siblings need the saved parent")?;
        let mut published = state
            .published
            .lock()
            .map_err(|_| anyhow::anyhow!("Cannot resume an interrupted confirmed sibling merge"))?;
        ensure!(!*published, "This prepared merge was already committed");
        ensure!(
            exact_current(current, &state.current)?,
            "Current edit changed after comparison; prepare the merge again"
        );
        state.store.verify_project_digest(self, project_sha256)?;
        let now = self.read_confirmed_child(material.id)?;
        let incoming = self.read_confirmed_child(state.incoming.id)?;
        let (base, base_timeline, fresh_base) = self
            .read_merge_revision(base_material.id)
            .context("Cannot reload the reviewed common parent")?;
        ensure!(
            base_material == &fresh_base
                && material == &now.material
                && state.incoming == incoming.material
                && exact_current(&now.timeline, current)?
                && prepared.base.as_ref() == Some(&base)
                && &now.revision == reviewed_current
                && prepared.incoming == incoming.revision,
            "A prepared revision changed; prepare the merge again"
        );
        Self::check_sibling_edits(&base_timeline, &fresh_base, &now, &incoming)?;
        let fresh = MergePlan::compare(Some(&base_timeline), current, &incoming.timeline)?;
        ensure!(
            fresh == prepared.plan,
            "Merge plan changed after comparison; prepare the merge again"
        );
        let timeline = fresh.apply_sibling_choices(current, choices)?;
        ensure!(
            &timeline != current,
            "No changes were selected for confirmed merge"
        );
        timeline
            .validate()
            .context("Invalid confirmed sibling merge candidate")?;

        let safety_revision = self
            .snapshot_checked(
                &format!("Before merge #{}", incoming.revision.id.get()),
                current,
                false,
                || {
                    // Failures here delete only the scoped temporary file. The
                    // directory isn't globally locked; we make no cross-file
                    // transaction promise beyond this final prepublication check.
                    publication_check()?;
                    state.store.verify(self)?;
                    base_material.verify(self)?;
                    material.verify(self)?;
                    state.incoming.verify(self)?;
                    state.store.verify_project_digest(self, project_sha256)
                },
            )
            .context("Current edit was not checkpointed; no merge was applied")?;
        *published = true;
        Ok(Merged {
            timeline,
            safety_revision,
        })
    }

    fn check_sibling_edits(
        parent: &Timeline,
        parent_material: &RevisionMaterial,
        current: &ConfirmedChild,
        incoming: &ConfirmedChild,
    ) -> Result<()> {
        Self::check_sibling_anchor(parent_material, current, incoming)?;
        for (name, child) in [("Current", current), ("Incoming", incoming)] {
            MergePlan::compare(Some(parent), parent, &child.timeline)?
                .check_supported_branch_child()
                .with_context(|| format!("{name} is not a supported child of the common parent"))?;
        }
        Ok(())
    }

    fn check_sibling_anchor(
        parent_material: &RevisionMaterial,
        current: &ConfirmedChild,
        incoming: &ConfirmedChild,
    ) -> Result<()> {
        ensure!(
            current.revision.id != incoming.revision.id
                && current.anchor == incoming.anchor
                && current.anchor.check(current.revision.id)? == parent_material.id
                && incoming.anchor.check(incoming.revision.id)? == parent_material.id
                && current.anchor == ParentAnchor::for_material(parent_material),
            "The children’s immediate parent claim does not match the saved parent bytes"
        );
        Ok(())
    }

    fn read_confirmed_child(&self, id: RevisionId) -> Result<ConfirmedChild> {
        let (file, material) = self.read_merge_file(id)?;
        let anchor = file
            .parent
            .clone()
            .context("Choose a saved v2 child with an explicit parent")?;
        let (revision, timeline) = self.resolve_revision(id, file)?;
        Ok(ConfirmedChild {
            revision,
            timeline,
            material,
            anchor,
        })
    }

    fn read_merge_file(&self, id: RevisionId) -> Result<(Envelope<Timeline>, RevisionMaterial)> {
        let material = RevisionMaterial::read(self, id)?;
        let file: Envelope<Timeline> =
            serde_json::from_slice(&material.bytes).context("Invalid branch JSON")?;
        file.check(id)?;
        Ok((file, material))
    }

    fn read_merge_revision(
        &self,
        id: RevisionId,
    ) -> Result<(Revision, Timeline, RevisionMaterial)> {
        let (file, material) = self.read_merge_file(id)?;
        let (revision, timeline) = self.resolve_revision(id, file)?;
        Ok((revision, timeline, material))
    }

    fn read<T: for<'de> Deserialize<'de>>(
        &self,
        path: &Path,
        id: RevisionId,
    ) -> Result<Envelope<T>> {
        let m = inspect(path)?.context("Missing branch revision")?;
        ensure!(
            regular(&m),
            "Branch revision must be a regular file, not a link"
        );
        ensure!(
            m.len() <= MAX_REVISION_BYTES,
            "Branch revision exceeds 4 MiB"
        );
        let file = File::open(path).context("Cannot open branch revision")?;
        // Limit bytes independently of pre-open size; reject a valid JSON prefix
        // followed by arbitrary additional bytes past the size cap.
        let mut data = vec![];
        BufReader::new(file)
            .take(MAX_REVISION_BYTES + 1)
            .read_to_end(&mut data)
            .context("Cannot read branch revision")?;
        ensure!(
            data.len() as u64 <= MAX_REVISION_BYTES,
            "Branch revision exceeds 4 MiB"
        );
        let file: Envelope<T> = serde_json::from_slice(&data).context("Invalid branch JSON")?;
        file.check(id)?;
        Ok(file)
    }

    fn directory_ready(&self, create: bool) -> Result<bool> {
        let mut data = inspect(&self.dir)?;
        if data.is_none() && create {
            match fs::create_dir(&self.dir) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).context("Cannot create the project branch folder"),
            }
            data = inspect(&self.dir)?;
        }
        let Some(data) = data else {
            return Ok(false);
        };
        ensure!(
            data.is_dir() && !linked(&data),
            "Branch folder is not a real directory; no existing file or link was changed"
        );
        Ok(true)
    }
}

struct ConfirmedChild {
    revision: Revision,
    timeline: Timeline,
    material: RevisionMaterial,
    anchor: ParentAnchor,
}

#[derive(Debug)]
struct StoreSeal {
    project: PathBuf,
    directory: PathBuf,
    project_file: FileSeal,
    branch_folder: same_file::Handle,
}

impl StoreSeal {
    fn read(store: &BranchStore) -> Result<Self> {
        ensure!(
            store.directory_ready(false)?,
            "Branch storage does not exist"
        );
        let (_, project_file) =
            open_regular(&store.project).context("Cannot identify the saved project file")?;
        let branch_folder = same_file::Handle::from_path(&store.dir)
            .context("Cannot identify the project branch folder")?;
        // Directory mtime is intentionally not pinned: unrelated branch
        // appends do not change either prepared revision.
        Ok(Self {
            project: store.project.clone(),
            directory: store.dir.clone(),
            project_file,
            branch_folder,
        })
    }

    fn project_digest(&self, store: &BranchStore) -> Result<String> {
        self.verify(store)?;
        let (file, version) = open_regular(&store.project)?;
        ensure!(
            version == self.project_file,
            "Saved project changed while checking confirmed branches"
        );
        ensure!(
            version.stamp.len <= MAX_CONFIRMED_PROJECT_BYTES,
            "Confirmed branches require a saved project no larger than 16 MiB"
        );
        let mut hash = Sha256::new();
        let mut reader = BufReader::new(file).take(MAX_CONFIRMED_PROJECT_BYTES + 1);
        let mut read = 0_u64;
        let mut scratch = [0_u8; 8192];
        loop {
            let n = reader.read(&mut scratch)?;
            if n == 0 {
                break;
            }
            read += n as u64;
            hash.update(&scratch[..n]);
        }
        ensure!(
            read == version.stamp.len && read <= MAX_CONFIRMED_PROJECT_BYTES,
            "Saved project changed while reading confirmed branches"
        );
        self.verify(store)?;
        Ok(hash.finish_hex())
    }

    fn verify_project_digest(&self, store: &BranchStore, expected: &str) -> Result<()> {
        ensure!(
            self.project_digest(store)? == expected,
            "Saved project bytes changed after comparison; prepare the merge again"
        );
        Ok(())
    }

    fn verify(&self, store: &BranchStore) -> Result<()> {
        ensure!(
            store.project == self.project && store.dir == self.directory,
            "Prepared merge belongs to a different project or branch store"
        );
        let fresh = Self::read(store).context("Prepared project or branch storage changed")?;
        ensure!(
            fresh.project_file == self.project_file && fresh.branch_folder == self.branch_folder,
            "Saved project or branch folder changed after comparison; prepare the merge again"
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RevisionMaterial {
    id: RevisionId,
    seal: FileSeal,
    bytes: Box<[u8]>,
}

impl RevisionMaterial {
    fn read(store: &BranchStore, id: RevisionId) -> Result<Self> {
        ensure!(
            store.directory_ready(false)?,
            "Branch storage does not exist"
        );
        let path = store.dir.join(id.basename());
        let (file, seal) = open_regular(&path)
            .with_context(|| format!("Cannot open regular branch revision #{}", id.get()))?;
        ensure!(
            seal.stamp.len <= MAX_REVISION_BYTES,
            "Branch revision exceeds 4 MiB"
        );
        let mut bytes = vec![];
        BufReader::new(file)
            .take(MAX_REVISION_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("Cannot read branch revision")?;
        ensure!(
            bytes.len() as u64 <= MAX_REVISION_BYTES,
            "Branch revision exceeds 4 MiB"
        );
        let (_, after) = open_regular(&path).context("Branch revision changed while reading")?;
        ensure!(
            seal == after && bytes.len() as u64 == seal.stamp.len,
            "Branch revision changed while reading"
        );
        Ok(Self {
            id,
            seal,
            bytes: bytes.into_boxed_slice(),
        })
    }

    fn verify(&self, store: &BranchStore) -> Result<()> {
        let fresh = Self::read(store, self.id)
            .with_context(|| format!("Cannot recheck branch revision #{}", self.id.get()))?;
        ensure!(
            self == &fresh,
            "Branch revision #{} changed after comparison; prepare the merge again",
            self.id.get()
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileSeal {
    // Holding the handle prevents an unlinked file's identity being recycled
    // while a prepared comparison is open.
    file: same_file::Handle,
    stamp: FileStamp,
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    fn read(metadata: &Metadata) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata
                .modified()
                .context("Cannot identify file modification time")?,
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// Observe a regular file by path and by open handle; reject a visibly
/// changed identity or replaced link rather than using a stale path binding.
fn open_regular(path: &Path) -> Result<(File, FileSeal)> {
    let before = inspect(path)?.context("Required file is missing")?;
    ensure!(regular(&before), "Expected a regular file, not a link");
    let file = File::open(path)?;
    let opened = file.metadata()?;
    ensure!(regular(&opened), "Expected an open regular file");
    let handle = same_file::Handle::from_file(file.try_clone()?)?;
    let named = same_file::Handle::from_path(path)?;
    let after = inspect(path)?.context("Required file disappeared")?;
    let stamp = FileStamp::read(&opened)?;
    ensure!(
        regular(&after)
            && handle == named
            && stamp == FileStamp::read(&before)?
            && stamp == FileStamp::read(&after)?,
        "File changed while opening"
    );
    Ok((
        file,
        FileSeal {
            file: handle,
            stamp,
        },
    ))
}

fn regular(metadata: &Metadata) -> bool {
    metadata.is_file() && !linked(metadata)
}

fn linked(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn inspect(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot inspect {}", path.display())),
    }
}

// Confirmed Current is the exact typed snapshot, not merely equivalent
// output. Canonical typed bytes distinguish persisted values that PartialEq
// deliberately equates, such as signed zero. Legacy comparison is unchanged.
fn exact_current(a: &Timeline, b: &Timeline) -> Result<bool> {
    if a != b {
        return Ok(false);
    }
    let encode = |timeline: &Timeline| -> Result<Vec<u8>> {
        let mut data = Vec::new();
        serde_json::to_writer(
            BoundedWriter::new(&mut data, MAX_CONFIRMED_PROJECT_BYTES),
            timeline,
        )
        .context("Cannot compare the exact saved Current snapshot")?;
        Ok(data)
    };
    Ok(encode(a)? == encode(b)?)
}

fn valid_name(name: &str) -> Result<String> {
    let name = name.trim();
    ensure!(!name.is_empty(), "Enter a revision name");
    ensure!(
        name.chars().count() <= MAX_NAME_CHARS && !name.chars().any(|ch| ch.is_control()),
        "Revision name accepts at most {MAX_NAME_CHARS} characters and no control codes"
    );
    Ok(name.to_owned())
}

fn media_paths(timeline: &mut Timeline) -> impl Iterator<Item = &mut PathBuf> {
    timeline
        .base
        .clips
        .iter_mut()
        .map(|clip| &mut clip.media.path)
        .chain(timeline.audio.iter_mut().map(|clip| &mut clip.path))
        .chain(
            timeline
                .overlays
                .iter_mut()
                .map(|clip| &mut clip.media.path),
        )
}

struct BoundedWriter<'a, W> {
    inner: &'a mut W,
    remaining: u64,
}
impl<'a, W> BoundedWriter<'a, W> {
    fn new(inner: &'a mut W, remaining: u64) -> Self {
        Self { inner, remaining }
    }
}
impl<W: Write> Write for BoundedWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() as u64 > self.remaining {
            return Err(std::io::Error::other("revision byte limit exceeded"));
        }
        let count = self.inner.write(data)?;
        self.remaining -= count as u64;
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{caption_model::CaptionText, model::Media};
    use std::sync::{Arc, Barrier};

    fn fixture() -> (tempfile::TempDir, PathBuf, Timeline, Timeline) {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("Cyrillic Night.kadrs");
        let media = home.path().join("media");
        fs::create_dir(&media).unwrap();
        // Branches only save editing metadata. Deliberately non-decodable sentinel verifies
        // this path does not probe media or include its bytes.
        let source = media.join("track-01.mp4");
        fs::write(&source, b"A_Media_Byte_Sentinel").unwrap();
        let mut a = Timeline::default();
        a.base
            .append(Media {
                path: source,
                duration_ms: 2400,
                has_audio: true,
            })
            .unwrap();
        a.save(&project).unwrap();
        let mut b = a.clone();
        b.base.trim(0, 100, 1450).unwrap();
        b.add_caption(CaptionText {
            start_ms: 160,
            end_ms: 850,
            text: "Ночной дубль".into(),
        })
        .unwrap();
        (home, project, a, b)
    }

    #[test]
    fn named_snapshot_restore_is_immutable_and_checkpoints_current() {
        let (_home, project, a, b) = fixture();
        let original = fs::read(&project).unwrap();
        let store = BranchStore::for_project(&project).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(!store.directory().exists());
        let r = store.snapshot("  Основной монтаж  ", &a).unwrap();
        assert_eq!(r.name, "Основной монтаж");
        assert_eq!(r.duration_ms, 2400);
        let first = store.directory().join(r.id.basename());
        let bytes = fs::read(&first).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.contains("media/track-01.mp4"));
        assert!(!text.contains("A_Media_Byte_Sentinel"));
        assert!(!text.contains(project.parent().unwrap().to_str().unwrap()));
        assert!(store.restore(r.id, &a).unwrap().safety_revision.is_none());
        let restored = store.restore(r.id, &b).unwrap();
        assert_eq!(restored.timeline, a);
        let checkpoint = restored.safety_revision.unwrap();
        assert_eq!(checkpoint.name, "Before restore #1");
        assert_eq!(store.load(checkpoint.id).unwrap().1, b);
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(fs::read(&first).unwrap(), bytes);
        assert_eq!(fs::read(&project).unwrap(), original);
    }

    #[test]
    fn bundled_media_relocate_with_relative_paths_and_original_is_unchanged() {
        let (home, project, _, before) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        let r = store.snapshot("Alternate", &before).unwrap();
        let new_parent = tempfile::tempdir().unwrap();
        let relocated = new_parent.path().join("nested data");
        fs::rename(home.path(), &relocated).unwrap();
        let moved =
            BranchStore::for_project(&relocated.join(project.file_name().unwrap())).unwrap();
        let (_, actual) = moved.load(r.id).unwrap();
        let mut expected = before;
        expected.base.clips[0].media.path = relocated.join("media/track-01.mp4");
        assert_eq!(actual, expected);
        assert_eq!(
            fs::read(&actual.base.clips[0].media.path).unwrap(),
            b"A_Media_Byte_Sentinel"
        );
        assert_eq!(moved.list().unwrap()[0].revision.as_ref().unwrap(), &r);
    }

    #[test]
    fn invalid_or_future_revisions_do_not_destroy_valid_ones() {
        let (_home, project, a, b) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        assert!(store.snapshot("bad\nname", &a).is_err());
        assert!(store.snapshot(&"☀".repeat(MAX_NAME_CHARS + 1), &a).is_err());
        let valid = store.snapshot("valid", &a).unwrap();
        let corrupt = store.directory().join("revision-0002.kbranch");
        let mut next = serde_json::from_slice::<serde_json::Value>(
            &fs::read(store.directory().join(valid.id.basename())).unwrap(),
        )
        .unwrap();
        next["version"] = 101.into();
        next["id"] = 2.into();
        fs::write(&corrupt, serde_json::to_vec(&next).unwrap()).unwrap();
        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].revision.is_err());
        assert!(store.restore(rows[0].id, &b).is_err());
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(store.load(valid.id).unwrap().1, a);
        assert_eq!(
            fs::read(&corrupt).unwrap(),
            serde_json::to_vec(&next).unwrap()
        );
    }

    #[test]
    fn failed_checkpoint_and_invalid_project_change_no_working_file() {
        let (_home, project, a, b) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        let orig = fs::read(&project).unwrap();
        let rev = store.snapshot("Original", &a).unwrap();
        // Occupied maximum ID (not overwritten even though unusable).
        let reserved = store.directory().join(RevisionId(MAX_REVISIONS).basename());
        fs::write(&reserved, b"unrelated").unwrap();
        assert!(
            format!("{:#}", store.restore(rev.id, &b).unwrap_err()).contains("not checkpointed")
        );
        assert!(store.restore(rev.id, &a).unwrap().safety_revision.is_none());
        assert_eq!(fs::read(reserved).unwrap(), b"unrelated");
        assert_eq!(fs::read(&project).unwrap(), orig);
        assert!(BranchStore::for_project(project.with_extension("missing").as_path()).is_err());
    }

    #[test]
    fn prepublication_stale_failure_cleans_the_synced_temporary_file() {
        let (_home, project, current, _) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        let original = fs::read(&project).unwrap();
        let initial = store.snapshot("Initial", &current).unwrap();
        let existing = store.directory().join(initial.id.basename());
        let bytes = fs::read(&existing).unwrap();
        let error = store
            .snapshot_checked("Before merge #2", &current, false, || {
                assert!(fs::read_dir(store.directory()).unwrap().any(|entry| {
                    let entry = entry.unwrap();
                    entry.file_name().to_string_lossy().starts_with(".pending-")
                        && entry.metadata().unwrap().len() > 0
                }));
                bail!("guard invalidated after staging")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "guard invalidated after staging");
        assert_eq!(fs::read_dir(store.directory()).unwrap().count(), 1);
        assert_eq!(fs::read(existing).unwrap(), bytes);
        assert_eq!(fs::read(&project).unwrap(), original);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reviewed_autocut_checks_after_staging_and_keeps_old_revisions_on_late_replacement() {
        use crate::media_source_witness::MediaSourceWitness;
        use std::{fs::FileTimes, os::unix::fs::MetadataExt};

        let (home, project, current, _) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        let original = fs::read(&project).unwrap();
        let initial = store.snapshot("Before AutoCut", &current).unwrap();
        let existing = store.directory().join(initial.id.basename());
        let bytes = fs::read(&existing).unwrap();
        let path = &current.base.clips[0].media.path;
        let receipt = MediaSourceWitness::capture(path).unwrap();
        let metadata = fs::metadata(path).unwrap();
        let replacement = home.path().join("Remade exact bytes");
        fs::copy(path, &replacement).unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(FileTimes::new().set_modified(metadata.modified().unwrap()))
            .unwrap();
        receipt.revalidate().unwrap();
        let error = store
            .snapshot_reviewed_autocut("Late AutoCut", &current, || {
                assert!(fs::read_dir(store.directory()).unwrap().any(|entry| {
                    let entry = entry.unwrap();
                    entry.file_name().to_string_lossy().starts_with(".pending-")
                        && entry.metadata().unwrap().len() > 0
                }));
                fs::rename(&replacement, path)?;
                let new = fs::metadata(path)?;
                assert_eq!(new.len(), metadata.len());
                assert_eq!(new.modified()?, metadata.modified()?);
                assert_ne!(new.ino(), metadata.ino());
                receipt.revalidate()
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("changed"), "{error:#}");
        assert_eq!(fs::read_dir(store.directory()).unwrap().count(), 1);
        assert_eq!(fs::read(existing).unwrap(), bytes);
        assert_eq!(fs::read(&project).unwrap(), original);
        assert_eq!(store.list().unwrap().len(), 1);
        let next = store
            .snapshot("Next deliberate snapshot", &current)
            .unwrap();
        assert_eq!(next.id.get(), initial.id.get() + 1);
    }

    #[test]
    fn concurrent_publish_keeps_both_revisions() {
        let (_home, project, a, _) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let revisions = std::thread::scope(|scope| {
            let one = scope.spawn(|| {
                barrier.wait();
                store.snapshot("One", &a).unwrap()
            });
            let two = scope.spawn(|| {
                barrier.wait();
                store.snapshot("Two", &a).unwrap()
            });
            (one.join().unwrap(), two.join().unwrap())
        });
        assert_ne!(revisions.0.id, revisions.1.id);
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(store.load(revisions.0.id).unwrap().0.name, "One");
        assert_eq!(store.load(revisions.1.id).unwrap().0.name, "Two");
    }

    #[test]
    fn limit_json_bytes_and_never_uses_non_directory_sidecar() {
        let (_home, project, a, _) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        fs::write(store.directory(), b"existing").unwrap();
        assert!(store.snapshot("Other", &a).is_err());
        assert_eq!(fs::read(store.directory()).unwrap(), b"existing");
        fs::remove_file(store.directory()).unwrap();
        let rev = store.snapshot("Other", &a).unwrap();
        let file = store.directory().join(rev.id.basename());
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(MAX_REVISION_BYTES + 1)
            .unwrap();
        assert!(store.load(rev.id).is_err());
        assert!(store.list().unwrap()[0].revision.is_err());
        let mut out = vec![];
        let mut writer = BoundedWriter::new(&mut out, 3);
        assert!(writer.write_all(b"1234").is_err());
        writer.write_all(b"123").unwrap();
        assert_eq!(out.as_slice(), b"123");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_folder_and_revision_file() {
        use std::os::unix::fs::symlink;
        let (home, project, a, _) = fixture();
        let store = BranchStore::for_project(&project).unwrap();
        let unrelated = home.path().join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        symlink(&unrelated, store.directory()).unwrap();
        assert!(store.snapshot("Other", &a).is_err());
        assert_eq!(fs::read_dir(&unrelated).unwrap().count(), 0);
        fs::remove_file(store.directory()).unwrap();
        let rev = store.snapshot("Other", &a).unwrap();
        let new_id = RevisionId::new(2).unwrap();
        symlink(
            store.directory().join(rev.id.basename()),
            store.directory().join(new_id.basename()),
        )
        .unwrap();
        assert!(store.load(new_id).is_err());
        assert_eq!(store.list().unwrap().len(), 2);
    }

    struct Siblings {
        _home: tempfile::TempDir,
        project: PathBuf,
        store: BranchStore,
        base: Timeline,
        current: Timeline,
        incoming: Timeline,
        parent: Revision,
        left: Revision,
        right: Revision,
    }

    fn siblings() -> Result<Siblings> {
        let (home, project, mut base, _) = fixture();
        let media = base.base.clips[0].media.clone();
        for i in 1..4 {
            let mut other = media.clone();
            other.path = media.path.with_file_name(format!("other {i}.mp4"));
            fs::write(&other.path, [i])?;
            base.base.append(other)?;
        }
        base.save(&project)?;
        let mut current = base.clone();
        let mut incoming = base.clone();
        // Two true conflicts, an optional Incoming-only value and one Current-only value.
        for (i, volume) in [(0, 0.72), (1, 0.82), (3, 0.15)] {
            current.base.clips[i].volume = volume;
        }
        for (i, volume) in [(0, 0.63), (1, 0.51), (2, 0.42)] {
            incoming.base.clips[i].volume = volume;
        }
        let store = BranchStore::for_project(&project)?;
        let parent = store.snapshot("Explicit root", &base)?;
        let left = store.snapshot_child("Current child", &current, parent.id)?;
        let right = store.snapshot_child("Incoming child", &incoming, parent.id)?;
        Ok(Siblings {
            _home: home,
            project,
            store,
            base,
            current,
            incoming,
            parent,
            left,
            right,
        })
    }

    const MIXED: [(MergeKey, MergeChoice); 3] = [
        (MergeKey::ClipVolume(1), MergeChoice::KeepCurrent),
        (MergeKey::ClipVolume(2), MergeChoice::TakeIncoming),
        (MergeKey::ClipVolume(3), MergeChoice::TakeIncoming),
    ];

    #[test]
    fn explicit_anchored_bytes_and_mixed_confirmed_choices_publish_one_plain_safety_revision(
    ) -> Result<()> {
        let s = siblings()?;
        let file = |r: &Revision| s.store.directory().join(r.id.basename());
        let untouched: Vec<_> = [&s.parent, &s.left, &s.right]
            .into_iter()
            .map(|r| fs::read(file(r)).unwrap())
            .collect();
        let project_bytes = fs::read(&s.project)?;
        let root: serde_json::Value = serde_json::from_slice(&untouched[0])?;
        assert_eq!(root["version"], 1);
        assert!(root.get("parent").is_none());
        for child in &untouched[1..] {
            let actual: serde_json::Value = serde_json::from_slice(child)?;
            assert_eq!(actual["version"], 2);
            assert_eq!(actual["parent"]["id"], s.parent.id.get());
            assert_eq!(actual["parent"]["sha256"], sha256_hex(&untouched[0]));
            assert_eq!(actual["parent"].as_object().unwrap().len(), 2);
        }
        assert_eq!(
            s.store.load(s.left.id)?,
            (s.left.clone(), s.current.clone())
        );
        assert_eq!(
            s.store.load(s.right.id)?,
            (s.right.clone(), s.incoming.clone())
        );

        let confirmed = s
            .store
            .prepare_sibling_merge(s.left.id, s.right.id, &s.current)?;
        assert_eq!(confirmed.confirmed_current(), Some(&s.left));
        assert_eq!(confirmed.base.as_ref(), Some(&s.parent));
        assert_eq!(confirmed.incoming, s.right);
        let manual = s
            .store
            .prepare_selective_merge(Some(s.parent.id), s.right.id, &s.current)?;
        assert!(manual.confirmed_current().is_none());
        assert!(s
            .store
            .commit_sibling_merge(&manual, &s.current, &MIXED)
            .is_err());
        assert!(s
            .store
            .commit_selective_merge(&confirmed, &s.current, &[MergeKey::ClipVolume(3)])
            .is_err());
        assert_eq!(s.store.list()?.len(), 3);
        let mixed = s
            .store
            .commit_sibling_merge(&confirmed, &s.current, &MIXED)?;
        let mut expected = s.current.clone();
        expected.base.clips[1].volume = 0.51;
        expected.base.clips[2].volume = 0.42;
        assert_eq!(mixed.timeline, expected);
        assert_eq!(mixed.safety_revision.parent, None);
        let safety: serde_json::Value =
            serde_json::from_slice(&fs::read(file(&mixed.safety_revision))?)?;
        assert_eq!(safety["version"], 1);
        assert!(safety.get("parent").is_none());
        assert_eq!(s.store.load(mixed.safety_revision.id)?.1, s.current);
        assert_eq!(s.store.list()?.len(), 4);
        assert!(s
            .store
            .commit_sibling_merge(&confirmed.clone(), &s.current, &MIXED)
            .is_err());
        for (revision, original) in [&s.parent, &s.left, &s.right].into_iter().zip(untouched) {
            assert_eq!(fs::read(file(revision))?, original);
        }
        assert_eq!(fs::read(&s.project)?, project_bytes);
        assert_eq!(
            fs::read(&s.base.base.clips[0].media.path)?,
            b"A_Media_Byte_Sentinel"
        );
        Ok(())
    }

    #[test]
    fn reject_missing_noop_duplicate_stale_swapped_and_prepublication_fault() -> Result<()> {
        let s = siblings()?;
        let before = fs::read(&s.project)?;
        let confirmed = s
            .store
            .prepare_sibling_merge(s.left.id, s.right.id, &s.current)?;
        for invalid in [
            Vec::new(),
            MIXED[..1].to_vec(),
            vec![MIXED[0], MIXED[0], MIXED[1]],
            vec![
                (MergeKey::ClipVolume(1), MergeChoice::KeepCurrent),
                (MergeKey::ClipVolume(2), MergeChoice::KeepCurrent),
            ],
        ] {
            assert!(s
                .store
                .commit_sibling_merge(&confirmed, &s.current, &invalid)
                .is_err());
        }
        assert!(s
            .store
            .prepare_sibling_merge(s.right.id, s.left.id, &s.current)
            .is_err());
        assert!(s
            .store
            .prepare_sibling_merge(s.parent.id, s.right.id, &s.current)
            .is_err());
        assert!(s
            .store
            .prepare_sibling_merge(s.left.id, s.left.id, &s.current)
            .is_err());
        let mut stale = s.current.clone();
        stale.base.clips[0].volume = 0.31;
        assert!(s
            .store
            .commit_sibling_merge(&confirmed, &stale, &MIXED)
            .is_err());

        let fault = s
            .store
            .commit_sibling_merge_checked(&confirmed, &s.current, &MIXED, || {
                assert!(fs::read_dir(s.store.directory())?.any(|entry| {
                    entry.is_ok_and(|e| e.file_name().to_string_lossy().starts_with(".pending-"))
                }));
                bail!("simulated fault before the immutable publication")
            })
            .unwrap_err();
        assert!(format!("{fault:#}").contains("simulated fault"));
        assert_eq!(fs::read_dir(s.store.directory())?.count(), 3);
        assert_eq!(fs::read(&s.project)?, before);
        assert!(s
            .store
            .commit_sibling_merge(&confirmed, &s.current, &MIXED)
            .is_ok());
        Ok(())
    }

    #[test]
    fn every_input_byte_stream_is_rechecked_after_the_safety_file_was_staged() -> Result<()> {
        for changed in 0..4 {
            let s = siblings()?;
            let prepared = s
                .store
                .prepare_sibling_merge(s.left.id, s.right.id, &s.current)?;
            let target = match changed {
                0 => s.store.directory().join(s.parent.id.basename()),
                1 => s.store.directory().join(s.left.id.basename()),
                2 => s.store.directory().join(s.right.id.basename()),
                _ => s.project.clone(),
            };
            let original = fs::read(&target)?;
            let err = s
                .store
                .commit_sibling_merge_checked(&prepared, &s.current, &MIXED, || {
                    // Whitespace changes do not change typed values but do change exact bytes.
                    File::options()
                        .append(true)
                        .open(&target)?
                        .write_all(b" ")?;
                    Ok(())
                })
                .unwrap_err();
            assert!(format!("{err:#}").contains("not checkpointed"));
            assert_eq!(fs::read_dir(s.store.directory())?.count(), 3);
            assert_eq!(fs::read(&target)?, [original, b" ".to_vec()].concat());
            if changed == 0 {
                assert!(s
                    .store
                    .prepare_sibling_merge(s.left.id, s.right.id, &s.current)
                    .is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_anchors_foreign_edits_lock_and_repository_caps_fail_closed() -> Result<()> {
        let s = siblings()?;
        let changed = s.store.directory().join(s.right.id.basename());
        let raw = fs::read(&changed)?;
        let prior: serde_json::Value = serde_json::from_slice(&raw)?;
        let mut outer = prior.clone();
        outer["parent"] = serde_json::Value::Null;
        for invalid in [
            outer,
            {
                let mut w = prior.clone();
                w["parent"]["sha256"] = "A".repeat(64).into();
                w
            },
            {
                let mut w = prior.clone();
                w["parent"]["id"] = s.right.id.get().into();
                w
            },
            {
                let mut w = prior.clone();
                w["version"] = 1.into();
                w
            },
        ] {
            fs::write(&changed, serde_json::to_vec(&invalid)?)?;
            assert!(s.store.load(s.right.id).is_err());
            assert!(s
                .store
                .prepare_sibling_merge(s.left.id, s.right.id, &s.current)
                .is_err());
        }
        let mut wrong_hash = prior.clone();
        wrong_hash["parent"]["sha256"] = "0".repeat(64).into();
        fs::write(&changed, serde_json::to_vec(&wrong_hash)?)?;
        assert_eq!(s.store.load(s.right.id)?.1, s.incoming);
        assert!(s
            .store
            .prepare_sibling_merge(s.left.id, s.right.id, &s.current)
            .is_err());
        let mut forged = prior;
        forged["timeline"]["base"]["width"] = 2048.into();
        fs::write(&changed, serde_json::to_vec(&forged)?)?;
        assert!(s.store.load(s.right.id).is_ok());
        assert!(s
            .store
            .prepare_sibling_merge(s.left.id, s.right.id, &s.current)
            .is_err());
        fs::write(&changed, raw)?;

        let mut foreign = s.base.clone();
        foreign.base.width = 2048;
        assert!(s
            .store
            .snapshot_child("out of scope", &foreign, s.parent.id)
            .is_err());
        let mut locked = s.current.clone();
        locked.track_locks.v1_edit = true;
        assert!(s
            .store
            .snapshot_child("locked", &locked, s.parent.id)
            .is_err());
        assert_eq!(s.store.list()?.len(), 3);
        // It is legal to explicitly parent a byte-identical editable child.
        let same = s
            .store
            .snapshot_child("no edits yet", &s.base, s.parent.id)?;
        assert_eq!(s.store.load(same.id)?.1, s.base);
        let limit_file = s
            .store
            .directory()
            .join(RevisionId(MAX_REVISIONS).basename());
        fs::write(&limit_file, b"reserved, never overwritten")?;
        let review = s
            .store
            .prepare_sibling_merge(s.left.id, s.right.id, &s.current)?;
        assert!(s
            .store
            .commit_sibling_merge(&review, &s.current, &MIXED)
            .is_err());
        assert!(s
            .store
            .snapshot_child("limit", &s.base, s.parent.id)
            .is_err());
        assert_eq!(fs::read(limit_file)?, b"reserved, never overwritten");
        assert_eq!(fs::read_dir(s.store.directory())?.count(), 5);
        Ok(())
    }

    fn native_slip_fixture() -> Result<(Siblings, crate::media::MediaTools)> {
        use crate::native_v1::NativeV1;
        use crate::precision_edit::{plan_native, Operation};

        let home = tempfile::tempdir()?;
        let tools = crate::media::MediaTools::discover()?;
        let source = home.path().join("silent-original.mp4");
        let output = crate::media::command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x48:r=24:d=2",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-bf",
                "0",
                "-an",
                "-video_track_timescale",
                "24000",
            ])
            .arg(&source)
            .output()?;
        ensure!(
            output.status.success(),
            "Cannot generate native source: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut base = Timeline::default();
        base.base.fps = 24;
        base.base.append(tools.probe(&source)?)?;
        base.base.trim(0, 500, 1000)?;
        base.native_v1 = Some(NativeV1::from_legacy(&base)?);
        let id = base.base.clips[0].id;
        let current = plan_native(&base, id, Operation::Slip, -1, false)?
            .context("Current must be a real Slip")?
            .timeline;
        let incoming = plan_native(&base, id, Operation::Slip, 2, false)?
            .context("Incoming must be a real Slip")?
            .timeline;
        let project = home.path().join("Native.kadrs");
        base.save(&project)?;
        let store = BranchStore::for_project(&project)?;
        let parent = store.snapshot("Common parent", &base)?;
        let left = store.snapshot_native_slip_child("Current", &current, parent.id, id)?;
        let right = store.snapshot_native_slip_child("Incoming", &incoming, parent.id, id)?;
        Ok((
            Siblings {
                _home: home,
                project,
                store,
                base,
                current,
                incoming,
                parent,
                left,
                right,
            },
            tools,
        ))
    }

    #[test]
    fn native_slip_store_keeps_legacy_wire_and_publishes_exactly_one_safety_on_take() -> Result<()>
    {
        use crate::branches_native_slip_source::verify_native_branch_slip_source;
        use std::sync::atomic::AtomicBool;

        let (s, tools) = native_slip_fixture()?;
        let clip_id = s.base.base.clips[0].id;
        let file = |r: &Revision| s.store.directory().join(r.id.basename());
        let parent_bytes = fs::read(file(&s.parent))?;
        let project = fs::read(&s.project)?;
        let child_bytes = [fs::read(file(&s.left))?, fs::read(file(&s.right))?];
        let media = &s.base.base.clips[0].media.path;
        let original = fs::read(media)?;
        for data in &child_bytes {
            let child: serde_json::Value = serde_json::from_slice(data)?;
            assert_eq!(child["version"], ANCHORED_BRANCH_VERSION);
            assert_eq!(child["parent"]["id"], s.parent.id.get());
            assert_eq!(child["parent"]["sha256"], sha256_hex(&parent_bytes));
            assert_eq!(child["parent"].as_object().unwrap().len(), 2);
        }
        assert!(s
            .store
            .prepare_sibling_merge(s.left.id, s.right.id, &s.current)
            .is_err());
        assert!(s
            .store
            .snapshot_child("Not an ordinary child", &s.incoming, s.parent.id)
            .is_err());
        assert!(s
            .store
            .prepare_native_slip_sibling(s.right.id, s.left.id, &s.current, clip_id)
            .is_err());
        assert!(s
            .store
            .prepare_native_slip_sibling(s.parent.id, s.right.id, &s.current, clip_id)
            .is_err());

        let review = s
            .store
            .prepare_native_slip_sibling(s.left.id, s.right.id, &s.current, clip_id)?;
        assert_eq!(review.base(), &s.parent);
        assert_eq!(review.current(), &s.left);
        assert_eq!(review.incoming(), &s.right);
        assert!(review.review().conflict());
        let witness =
            verify_native_branch_slip_source(&tools, review.review(), &AtomicBool::new(false))?;
        assert!(s
            .store
            .commit_native_slip_sibling(&review, &s.current, None, &witness)
            .is_err());
        assert!(s
            .store
            .commit_native_slip_sibling(
                &review,
                &s.current,
                Some(NativeSlipChoice::KeepCurrent),
                &witness,
            )?
            .is_none());
        assert_eq!(fs::read_dir(s.store.directory())?.count(), 3);

        let merged = s
            .store
            .commit_native_slip_sibling(
                &review,
                &s.current,
                Some(NativeSlipChoice::TakeIncoming),
                &witness,
            )?
            .context("Take must change the selected source trim")?;
        assert!(exact_current(&merged.timeline, &s.incoming)?);
        let safety: serde_json::Value =
            serde_json::from_slice(&fs::read(file(&merged.safety_revision))?)?;
        assert_eq!(safety["version"], BRANCH_VERSION);
        assert!(safety.get("parent").is_none());
        assert!(exact_current(
            &s.store.load(merged.safety_revision.id)?.1,
            &s.current
        )?);
        assert!(s
            .store
            .commit_native_slip_sibling(
                &review.clone(),
                &s.current,
                Some(NativeSlipChoice::TakeIncoming),
                &witness,
            )
            .is_err());
        assert_eq!(fs::read_dir(s.store.directory())?.count(), 4);
        assert_eq!(fs::read(file(&s.parent))?, parent_bytes);
        assert_eq!(fs::read(file(&s.left))?, child_bytes[0]);
        assert_eq!(fs::read(file(&s.right))?, child_bytes[1]);
        assert_eq!(fs::read(&s.project)?, project);
        assert_eq!(fs::read(media)?, original);
        Ok(())
    }

    #[test]
    fn native_slip_store_rejects_wrong_witness_live_or_branch_bytes_without_publication(
    ) -> Result<()> {
        use crate::branches_native_slip_source::verify_native_branch_slip_source;
        use std::sync::atomic::AtomicBool;

        let (s, tools) = native_slip_fixture()?;
        let clip_id = s.base.base.clips[0].id;
        let unchanged =
            s.store
                .snapshot_native_slip_child("Unchanged", &s.base, s.parent.id, clip_id)?;
        let review = s
            .store
            .prepare_native_slip_sibling(s.left.id, s.right.id, &s.current, clip_id)?;
        let alternate =
            s.store
                .prepare_native_slip_sibling(unchanged.id, s.right.id, &s.base, clip_id)?;
        let cancel = AtomicBool::new(false);
        let witness = verify_native_branch_slip_source(&tools, review.review(), &cancel)?;
        let wrong = verify_native_branch_slip_source(&tools, alternate.review(), &cancel)?;
        let take = Some(NativeSlipChoice::TakeIncoming);
        assert!(s
            .store
            .commit_native_slip_sibling(&review, &s.current, take, &wrong)
            .is_err());
        let mut live = s.current.clone();
        live.base.clips[0].volume = 0.25;
        assert!(s
            .store
            .commit_native_slip_sibling(&review, &live, take, &witness)
            .is_err());

        let other_project = s.project.with_file_name("Other.kadrs");
        s.base.save(&other_project)?;
        let other = BranchStore::for_project(&other_project)?;
        assert!(other
            .commit_native_slip_sibling(&review, &s.current, take, &witness)
            .is_err());
        assert!(!other.directory().exists());
        let original = fs::read(&s.project)?;
        let child = s.store.directory().join(s.right.id.basename());
        File::options().append(true).open(&child)?.write_all(b" ")?;
        assert!(exact_current(&s.store.load(s.right.id)?.1, &s.incoming)?);
        assert!(s
            .store
            .commit_native_slip_sibling(&review, &s.current, take, &witness)
            .is_err());
        assert_eq!(fs::read_dir(s.store.directory())?.count(), 4);
        assert_eq!(fs::read(&s.project)?, original);
        Ok(())
    }

    #[test]
    fn native_slip_store_rejects_changed_source_and_never_overwrites_full_store() -> Result<()> {
        use crate::branches_native_slip_source::verify_native_branch_slip_source;
        use std::sync::atomic::AtomicBool;

        let (s, tools) = native_slip_fixture()?;
        let clip_id = s.base.base.clips[0].id;
        let prepared = s
            .store
            .prepare_native_slip_sibling(s.left.id, s.right.id, &s.current, clip_id)?;
        let cancel = AtomicBool::new(false);
        let witness = verify_native_branch_slip_source(&tools, prepared.review(), &cancel)?;
        let take = Some(NativeSlipChoice::TakeIncoming);
        let reserved = s
            .store
            .directory()
            .join(RevisionId(MAX_REVISIONS).basename());
        fs::write(&reserved, b"existing revision-slot placeholder")?;
        assert!(s
            .store
            .commit_native_slip_sibling(&prepared, &s.current, take, &witness)
            .is_err());
        assert_eq!(fs::read(&reserved)?, b"existing revision-slot placeholder");
        fs::remove_file(&reserved)?;

        let media = &s.base.base.clips[0].media.path;
        let replacement = media.with_file_name("replacement.mp4");
        let bytes = fs::read(media)?;
        fs::write(&replacement, &bytes)?;
        // Move away first for hosts where rename cannot replace an existing file.
        let prior = media.with_file_name("prior.mp4");
        fs::rename(media, &prior)?;
        fs::rename(replacement, media)?;
        let error = s
            .store
            .commit_native_slip_sibling(&prepared, &s.current, take, &witness)
            .unwrap_err();
        assert!(!format!("{error:#}").contains("already committed"));
        assert_eq!(fs::read_dir(s.store.directory())?.count(), 3);
        assert_eq!(fs::read(media)?, bytes);
        Ok(())
    }
}

#[cfg(test)]
mod weight_mode_store_tests {
    use super::*;
    use crate::{
        branches_weight_mode_source::verify_weight_mode_sources,
        foundation::graph::{GraphNodeKind, TransitionPreset, WeightCombineOp},
        media::{command, MediaTools},
    };
    use std::sync::atomic::AtomicBool;

    struct Fixture {
        home: tempfile::TempDir,
        project: PathBuf,
        store: BranchStore,
        base: Timeline,
        changed: Timeline,
        parent: Revision,
        left: Revision,
        right: Revision,
        id: u64,
    }

    fn fixture() -> Result<Fixture> {
        let home = tempfile::tempdir()?;
        let dir = home.path().join("original");
        fs::create_dir(&dir)?;
        let tools = MediaTools::discover()?;
        let mut base = Timeline::default();
        base.base.width = 96;
        base.base.height = 64;
        base.base.fps = 60;
        for color in ["blue", "red"] {
            let clip = dir.join(format!("{color}.mp4"));
            let output = command(tools.ffmpeg())
                .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("color={color}:s=96x64:r=60:d=1"))
                .args(["-c:v", "libx264", "-threads", "1", "-an"])
                .arg(&clip)
                .output()?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            base.append_video(tools.probe(&clip)?)?;
        }
        let id = base.base.clips[0].id;
        let min = TransitionPreset::weight_combine(WeightCombineOp::Min);
        base.set_transition_graph(id, 500, min.clone())?;
        let mut max = min;
        for node in &mut max.graph.nodes {
            if let GraphNodeKind::WeightCombine { op, .. } = &mut node.kind {
                *op = WeightCombineOp::Max;
            }
        }
        let mut changed = base.clone();
        changed.set_transition_graph(id, 500, max)?;
        let project = dir.join("weight.kadrs");
        base.save(&project)?;
        let store = BranchStore::for_project(&project)?;
        let parent = store.snapshot("Ordinary Parent", &base)?;
        let left = store.snapshot_weight_mode_child("Current", &base, parent.id, id)?;
        let right = store.snapshot_weight_mode_child("Incoming", &changed, parent.id, id)?;
        Ok(Fixture {
            home,
            project,
            store,
            base,
            changed,
            parent,
            left,
            right,
            id,
        })
    }

    #[test]
    fn exact_v48_v2_keep_and_equal_write_zero_then_one_true_take_shared_across_clones() -> Result<()>
    {
        let f = fixture()?;
        let cancel = AtomicBool::new(false);
        let before = fs::read(&f.project)?;
        let branch_dirs =
            [f.parent.id, f.left.id, f.right.id].map(|id| f.store.directory().join(id.basename()));
        let read =
            |p: &Path| -> Result<serde_json::Value> { Ok(serde_json::from_slice(&fs::read(p)?)?) };
        let parent_json = read(&branch_dirs[0])?;
        assert_eq!(parent_json["version"], 1);
        assert_eq!(parent_json["timeline_version"], 48);
        let parent_bytes = fs::read(&branch_dirs[0])?;
        for child in &branch_dirs[1..] {
            let json = read(child)?;
            assert_eq!(json["version"], 2);
            assert_eq!(json["timeline_version"], 48);
            assert_eq!(json["parent"]["sha256"], sha256_hex(&parent_bytes));
        }
        assert!(f
            .store
            .snapshot_weight_mode_child("Wrong v2 parent", &f.base, f.left.id, f.id)
            .is_err());
        assert!(f
            .store
            .prepare_weight_mode_sibling(f.parent.id, f.right.id, &f.base, f.id)
            .is_err());
        let prepared = f
            .store
            .prepare_weight_mode_sibling(f.left.id, f.right.id, &f.base, f.id)?;
        let proof = verify_weight_mode_sources(prepared.review(), &cancel)?;
        assert_eq!(
            prepared.review().modes(),
            [
                WeightCombineOp::Min,
                WeightCombineOp::Min,
                WeightCombineOp::Max
            ]
        );
        assert!(f
            .store
            .commit_weight_mode_sibling(&prepared, &f.base, WeightModeChoice::KeepCurrent, &proof)?
            .is_none());
        assert_eq!(f.store.list()?.len(), 3);
        let equal =
            f.store
                .snapshot_weight_mode_child("Also Incoming", &f.changed, f.parent.id, f.id)?;
        let same = f
            .store
            .prepare_weight_mode_sibling(f.right.id, equal.id, &f.changed, f.id)?;
        let same_proof = verify_weight_mode_sources(same.review(), &cancel)?;
        assert!(f
            .store
            .commit_weight_mode_sibling(
                &same,
                &f.changed,
                WeightModeChoice::TakeIncoming,
                &same_proof
            )?
            .is_none());
        assert_eq!(f.store.list()?.len(), 4);

        let clone = prepared.clone();
        let result = f
            .store
            .commit_weight_mode_sibling(&prepared, &f.base, WeightModeChoice::TakeIncoming, &proof)?
            .context("a real mode delta")?;
        assert_eq!(result.timeline, f.changed);
        assert_eq!(f.store.load(result.safety_revision.id)?.1, f.base);
        assert_eq!(f.store.list()?.len(), 5);
        assert!(f
            .store
            .commit_weight_mode_sibling(&clone, &f.base, WeightModeChoice::TakeIncoming, &proof)
            .is_err());
        assert_eq!(f.store.list()?.len(), 5);
        assert_eq!(fs::read(&f.project)?, before);
        assert_eq!(fs::read(&branch_dirs[0])?, parent_bytes);
        Ok(())
    }

    #[test]
    fn stale_live_media_revision_save_and_store_do_not_publish() -> Result<()> {
        let f = fixture()?;
        let cancel = AtomicBool::new(false);
        let prepared = f
            .store
            .prepare_weight_mode_sibling(f.left.id, f.right.id, &f.base, f.id)?;
        let proof = verify_weight_mode_sources(prepared.review(), &cancel)?;
        let opposite = f
            .store
            .prepare_weight_mode_sibling(f.right.id, f.left.id, &f.changed, f.id)?;
        let wrong = verify_weight_mode_sources(opposite.review(), &cancel)?;
        let take = WeightModeChoice::TakeIncoming;
        let refused = || {
            assert!(f
                .store
                .commit_weight_mode_sibling(&prepared, &f.base, take, &wrong)
                .is_err());
            assert_eq!(f.store.list().unwrap().len(), 3);
        };
        refused();
        let mut different = f.base.clone();
        different.base.clips[0].volume = 0.8;
        assert!(f
            .store
            .commit_weight_mode_sibling(&prepared, &different, take, &proof)
            .is_err());
        assert!(f
            .store
            .prepare_weight_mode_sibling(f.left.id, f.right.id, &different, f.id)
            .is_err());

        let other_project = f.project.with_file_name("another.kadrs");
        fs::copy(&f.project, &other_project)?;
        let other_store = BranchStore::for_project(&other_project)?;
        assert!(other_store
            .commit_weight_mode_sibling(&prepared, &f.base, take, &proof)
            .is_err());
        assert!(!other_store.directory().exists());

        let limit = f
            .store
            .directory()
            .join(RevisionId(MAX_REVISIONS).basename());
        fs::write(&limit, b"do not overwrite the occupied last slot")?;
        assert!(f
            .store
            .commit_weight_mode_sibling(&prepared, &f.base, take, &proof)
            .is_err());
        assert_eq!(
            fs::read(&limit)?,
            b"do not overwrite the occupied last slot"
        );
        fs::remove_file(&limit)?;

        let first = &f.base.base.clips[0].media.path;
        let former = first.with_file_name("older-blue.mp4");
        fs::rename(first, &former)?;
        fs::copy(&former, first)?; // identical bytes are not the held source identity
        assert!(f
            .store
            .commit_weight_mode_sibling(&prepared, &f.base, take, &proof)
            .is_err());
        let renewed = verify_weight_mode_sources(prepared.review(), &cancel)?;
        let child = f.store.directory().join(f.right.id.basename());
        File::options().append(true).open(child)?.write_all(b" ")?;
        assert_eq!(f.store.load(f.right.id)?.1, f.changed);
        assert!(f
            .store
            .commit_weight_mode_sibling(&prepared, &f.base, take, &renewed)
            .is_err());
        let prepared = f
            .store
            .prepare_weight_mode_sibling(f.left.id, f.right.id, &f.base, f.id)?;
        let proof = verify_weight_mode_sources(prepared.review(), &cancel)?;
        File::options()
            .append(true)
            .open(&f.project)?
            .write_all(b" ")?;
        assert!(f
            .store
            .commit_weight_mode_sibling(&prepared, &f.base, take, &proof)
            .is_err());
        assert_eq!(f.store.list()?.len(), 3);
        Ok(())
    }

    #[test]
    fn moved_bundle_needs_fresh_review_and_keeps_relative_v2_sources() -> Result<()> {
        let f = fixture()?;
        let cancel = AtomicBool::new(false);
        let old = f
            .store
            .prepare_weight_mode_sibling(f.left.id, f.right.id, &f.base, f.id)?;
        let proof = verify_weight_mode_sources(old.review(), &cancel)?;
        let destination = f.home.path().join("moved");
        fs::rename(f.project.parent().unwrap(), &destination)?;
        let moved = BranchStore::for_project(&destination.join("weight.kadrs"))?;
        let (_, live) = moved.load(f.left.id)?;
        assert!(live
            .base
            .clips
            .iter()
            .all(|clip| clip.media.path.starts_with(&destination)));
        assert!(moved
            .commit_weight_mode_sibling(&old, &live, WeightModeChoice::KeepCurrent, &proof)
            .is_err());
        let fresh = moved.prepare_weight_mode_sibling(f.left.id, f.right.id, &live, f.id)?;
        let fresh_proof = verify_weight_mode_sources(fresh.review(), &cancel)?;
        assert!(moved
            .commit_weight_mode_sibling(&fresh, &live, WeightModeChoice::KeepCurrent, &fresh_proof)?
            .is_none());
        assert_eq!(moved.list()?.len(), 3);
        Ok(())
    }
}
