//! Public-cache tests on actual FFmpeg media and real filesystem changes.
use kadrs::{
    media::{command, MediaTools},
    proxy_cache::{ProxyCache, ProxySize, ProxyStatus},
};
use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

static SERIAL: Mutex<()> = Mutex::new(());

fn source(tools: &MediaTools, path: &Path) {
    let output = command(tools.ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=640x480:r=24:d=0.5",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
            "-video_track_timescale",
            "90000",
        ])
        .arg(path)
        .output()
        .expect("FFmpeg launches");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn change_stamp_times(file: &File, original: &fs::Metadata) {
    file.set_times(FileTimes::new().set_modified(original.modified().unwrap()))
        .unwrap();
}

#[test]
fn ready_entries_are_unique_immutable_per_setting_and_a_lease_outlives_cache() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg / FFprobe required for proxy tests");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Source # тест.mp4");
    source(&tools, &path);
    let original = fs::read(&path).unwrap();
    let cancel = AtomicBool::new(false);
    let cache = ProxyCache::new().unwrap();
    assert_eq!(cache.status(&path, ProxySize::P360), ProxyStatus::Missing);
    let mut progress = Vec::new();
    let first = cache
        .generate(&tools, &path, ProxySize::P360, &cancel, |p| {
            progress.push(p)
        })
        .unwrap();
    assert_eq!(first.spec().fps, 24);
    assert_eq!((first.spec().width, first.spec().height), (640, 480));
    assert_eq!(first.size(), ProxySize::P360);
    assert_eq!(first.source(), fs::canonicalize(&path).unwrap());
    assert_eq!(progress.first(), Some(&0.0));
    assert_eq!(progress.last(), Some(&1.0));
    assert!(progress.windows(2).all(|p| p[0] <= p[1]));
    assert!(fs::metadata(first.path()).unwrap().permissions().readonly());
    assert!(first.valid_for(&path));
    let old = first.path().to_owned();
    assert_eq!(cache.status(&path, ProxySize::P360), ProxyStatus::Ready);
    assert_eq!(cache.status(&path, ProxySize::P540), ProxyStatus::Missing);
    assert_eq!(cache.lookup(&path, ProxySize::P360).unwrap().path(), old);
    assert_eq!(
        cache
            .generate(&tools, &path, ProxySize::P360, &cancel, |_| {})
            .unwrap()
            .path(),
        old
    );
    assert_eq!(cache.clear_unused(), 0);
    assert!(format!(
        "{:#}",
        cache
            .generate(&tools, first.path(), ProxySize::P360, &cancel, |_| {})
            .unwrap_err()
    )
    .contains("cannot be used as an original"));
    assert_eq!(fs::read(&path).unwrap(), original);
    let workspace = old.parent().unwrap().to_owned();
    drop(cache);
    assert!(old.is_file(), "a live consumer lease must pin the file");
    assert!(first.valid_for(&path));
    drop(first);
    assert!(!old.exists());
    assert!(!workspace.exists());
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn replacement_and_sampled_in_place_change_do_not_reuse_the_proxy() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg / FFprobe required for proxy tests");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("original.mp4");
    source(&tools, &path);
    let meta = fs::metadata(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let cache = ProxyCache::new().unwrap();
    let cancel = AtomicBool::new(false);
    let held = cache
        .generate(&tools, &path, ProxySize::P360, &cancel, |_| {})
        .unwrap();
    let old = held.path().to_owned();
    fs::rename(&path, root.path().join("retired-original.mp4")).unwrap();
    fs::write(&path, &bytes).unwrap();
    let mut new_original = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    change_stamp_times(&new_original, &meta);
    assert_eq!(fs::metadata(&path).unwrap().len(), meta.len());
    assert!(!held.valid_for(&path)); // different file object, same size/time/bytes
    assert_eq!(cache.status(&path, ProxySize::P360), ProxyStatus::Stale);
    assert!(cache.lookup(&path, ProxySize::P360).is_none());
    let fresh = cache
        .generate(&tools, &path, ProxySize::P360, &cancel, |_| {})
        .unwrap();
    assert_ne!(fresh.path(), old);
    assert!(
        old.is_file(),
        "replacing the cache index cannot revoke a live lease"
    );
    assert!(fresh.valid_for(&path));

    let obs = new_original.metadata().unwrap();
    new_original.seek(SeekFrom::End(-1)).unwrap();
    new_original
        .write_all(&[bytes[bytes.len() - 1] ^ 0x80])
        .unwrap();
    new_original.sync_all().unwrap();
    change_stamp_times(&new_original, &obs);
    assert_eq!(new_original.metadata().unwrap().len(), obs.len());
    assert_eq!(
        new_original.metadata().unwrap().modified().unwrap(),
        obs.modified().unwrap()
    );
    assert!(!fresh.valid_for(&path)); // same file/size/mtime with changed sampled tail
    assert_eq!(cache.status(&path, ProxySize::P360), ProxyStatus::Stale);
    drop(held);
    assert!(!old.exists());
    assert!(path.exists());
}

#[test]
fn late_cancellation_keeps_no_stage_and_single_writer_cannot_be_reentered() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg / FFprobe required for proxy tests");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("source.mp4");
    let other = root.path().join("other.mp4");
    source(&tools, &path);
    fs::copy(&path, &other).unwrap();
    let cache = ProxyCache::new().unwrap();
    let first = cache
        .generate(
            &tools,
            &path,
            ProxySize::P360,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
    let workspace = first.path().parent().unwrap();
    let before = fs::read_dir(workspace).unwrap().count();
    let cancel = AtomicBool::new(false);
    let mut last = 0.0;
    let mut busy = false;
    let error = cache
        .generate(&tools, &other, ProxySize::P360, &cancel, |p| {
            last = p;
            if p >= 0.1 && !busy {
                let error = cache
                    .generate(
                        &tools,
                        &other,
                        ProxySize::P360,
                        &AtomicBool::new(false),
                        |_| {},
                    )
                    .unwrap_err();
                assert!(format!("{error:#}").contains("already being generated"));
                busy = true;
            }
            if p >= 0.96 {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
    assert!(format!("{error:#}").to_lowercase().contains("cancel"));
    assert!(busy && (0.96..1.0).contains(&last));
    assert_eq!(cache.status(&other, ProxySize::P360), ProxyStatus::Missing);
    assert_eq!(fs::read_dir(workspace).unwrap().count(), before);
    assert!(first.valid_for(&path));
    assert!(fs::read(&other).is_ok());
}

#[test]
fn publication_does_not_replace_an_existing_final_path_or_leave_staging() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg / FFprobe required for proxy tests");
    let root = tempfile::tempdir().unwrap();
    let source_a = root.path().join("source-a.mp4");
    let source_b = root.path().join("source-b.mp4");
    source(&tools, &source_a);
    fs::copy(&source_a, &source_b).unwrap();
    let cache = ProxyCache::new().unwrap();
    let cancel = AtomicBool::new(false);
    let first = cache
        .generate(&tools, &source_a, ProxySize::P360, &cancel, |_| {})
        .unwrap();
    let workspace = first.path().parent().unwrap();
    let collision = workspace.join("proxy-000002.mp4");
    let mut created = false;
    let error = cache
        .generate(&tools, &source_b, ProxySize::P360, &cancel, |progress| {
            if progress >= 0.96 && !created {
                let mut writer = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&collision)
                    .unwrap();
                writer.write_all(b"keep existing bytes").unwrap();
                created = true;
            }
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("without replacing"));
    assert!(created);
    assert_eq!(fs::read(&collision).unwrap(), b"keep existing bytes");
    assert_eq!(fs::read_dir(workspace).unwrap().count(), 2);
    assert_eq!(
        cache.status(&source_b, ProxySize::P360),
        ProxyStatus::Missing
    );
    assert!(first.valid_for(&source_a));
}

#[cfg(unix)]
#[test]
fn missing_or_symlink_replacement_is_stale_and_cleanup_never_unlinks_original() {
    use std::os::unix::fs::symlink;
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg / FFprobe required for proxy tests");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("source.mp4");
    let link = root.path().join("source-link.mp4");
    source(&tools, &path);
    let original = fs::read(&path).unwrap();
    symlink(&path, &link).unwrap();
    let cache = ProxyCache::new().unwrap();
    let cancel = AtomicBool::new(false);
    assert!(cache
        .generate(&tools, &link, ProxySize::P360, &cancel, |_| {})
        .is_err());
    let entry = cache
        .generate(&tools, &path, ProxySize::P360, &cancel, |_| {})
        .unwrap();
    let sealed = entry.path().to_owned();
    fs::remove_file(&sealed).unwrap();
    assert_eq!(cache.status(&path, ProxySize::P360), ProxyStatus::Stale);
    assert!(cache.lookup(&path, ProxySize::P360).is_none());
    symlink(&path, &sealed).unwrap();
    assert!(!entry.valid_for(&path));
    drop(cache);
    drop(entry);
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(fs::symlink_metadata(&sealed).is_err());
}
