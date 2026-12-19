//! Independent PCM16 originals and a real FFmpeg output barrier. The latter
//! uses the existing local tool-selection setting only in its test child.
#![cfg(target_os = "linux")]

use anyhow::{bail, ensure, Context, Result};
use kadrs::{
    media::MediaTools,
    rhythm_decode::{decode_rhythm_audio, decode_rhythm_audio_reviewed},
};
use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io::{BufWriter, Seek, SeekFrom, Write},
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant, SystemTime},
};

// A and B have identical byte lengths regardless of their declared rates.
const N: u32 = 288_000;

fn integer_frame(n: u32, seed: u32) -> [i16; 2] {
    [
        ((17 * n + 21 * seed) % 17_201) as i16 - 8_600,
        ((29 * n + 13 * seed) % 11_003) as i16 - 5_500,
    ]
}

fn sample(n: u32, seed: u32) -> [f32; 2] {
    integer_frame(n, seed).map(|x| f32::from(x) / 32768.0)
}

fn materialize(path: &Path, rate: u32, seed: u32) -> Result<()> {
    let mut out = BufWriter::new(File::create(path)?);
    out.write_all(b"RIFF")?;
    out.write_all(&(36 + 4 * N).to_le_bytes())?;
    out.write_all(b"WAVEfmt ")?;
    out.write_all(&16_u32.to_le_bytes())?;
    out.write_all(&1_u16.to_le_bytes())?; // uncompressed PCM
    out.write_all(&2_u16.to_le_bytes())?;
    out.write_all(&rate.to_le_bytes())?;
    out.write_all(&(rate * 4).to_le_bytes())?;
    out.write_all(&4_u16.to_le_bytes())?;
    out.write_all(&16_u16.to_le_bytes())?;
    out.write_all(b"data")?;
    out.write_all(&(4 * N).to_le_bytes())?;
    for i in 0..N {
        let [l, r] = integer_frame(i, seed);
        out.write_all(&l.to_le_bytes())?;
        out.write_all(&r.to_le_bytes())?;
    }
    out.flush()?;
    Ok(())
}

fn mirror_mtime(path: &Path, time: SystemTime) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)?
        .set_times(FileTimes::new().set_modified(time))?;
    assert_eq!(fs::metadata(path)?.modified()?, time);
    Ok(())
}

fn identical_old_cache_key_but_new_inode(old: &fs::Metadata, new: &fs::Metadata) -> Result<()> {
    assert_eq!(old.len(), new.len());
    assert_eq!(old.modified()?, new.modified()?);
    assert_ne!((old.dev(), old.ino()), (new.dev(), new.ino()));
    Ok(())
}

#[test]
fn guarded_decodes_real_replacement_despite_old_duration_cache_without_refreshing_it() -> Result<()>
{
    let tools = MediaTools::discover()?;
    let stop = AtomicBool::new(false);
    let dir = tempfile::tempdir()?;
    let live = dir.path().join("available authored original.wav");
    let replacement = dir.path().join("replacement exact bytes budget.wav");
    materialize(&live, 96_000, 14)?; // physical 3 seconds
    materialize(&replacement, 48_000, 605)?; // same byte length, physical 6 seconds
    let prior = fs::metadata(&live)?;
    let mtime = prior.modified()?;
    mirror_mtime(&replacement, mtime)?;
    identical_old_cache_key_but_new_inode(&prior, &fs::metadata(&replacement)?)?;

    let held_a = decode_rhythm_audio_reviewed(&tools, &live, 25, 30, &stop)?;
    assert_eq!(held_a.source_end_ms, 3000);
    held_a.source.revalidate_at(&live)?;
    // This existing public call intentionally writes the legacy cache.
    assert_eq!(tools.probe_audio(&live)?.1, 3000);
    fs::rename(&replacement, &live)?;
    identical_old_cache_key_but_new_inode(&prior, &fs::metadata(&live)?)?;
    assert!(held_a.source.revalidate_at(&live).is_err());

    let (begin, end) = (3137, 3493);
    let old_range = || decode_rhythm_audio(&tools, &live, begin, end, &stop);
    let err = old_range().unwrap_err().to_string();
    assert!(
        err.contains("3000 ms end"),
        "not the incumbent stale selection: {err}"
    );
    let b = decode_rhythm_audio_reviewed(&tools, &live, begin, end, &stop)?;
    b.source.revalidate_at(&live)?;
    assert_eq!(b.source_end_ms, 6000);
    assert_eq!(b.source.canonical_path(), live.canonicalize()?.as_path());
    assert_eq!(b.frames.len(), ((end - begin) * 48) as usize);
    for (i, &got) in b.frames.iter().enumerate() {
        assert_eq!(
            got.map(f32::to_bits),
            sample(begin as u32 * 48 + i as u32, 605).map(f32::to_bits),
            "s16 identity at selected stereo pair {i}"
        );
    }
    // Fresh authoring probe did not update or evict the unrelated cache.
    assert!(old_range().unwrap_err().to_string().contains("3000 ms end"));
    let err = decode_rhythm_audio_reviewed(&tools, &live, 5999, 6001, &stop).unwrap_err();
    assert!(format!("{err:#}").contains("6000 ms end"));
    let canceled = AtomicBool::new(true);
    let err = decode_rhythm_audio_reviewed(
        &tools,
        &dir.path().join("not available.wav"),
        0,
        3,
        &canceled,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("canceled"));

    // Deliberate in-place write, exact old length and mtime, same dev+inode.
    // Only the Unix change timestamp reveals this now-stale receipt.
    let before_edit = fs::metadata(&live)?;
    let start = Instant::now();
    loop {
        let mut file = OpenOptions::new().write(true).open(&live)?;
        file.seek(SeekFrom::Start(44))?;
        file.write_all(&[0x19, 0x7d, 0x03, 0x33])?;
        file.set_times(FileTimes::new().set_modified(mtime))?;
        let after_edit = fs::metadata(&live)?;
        assert_eq!(
            (
                after_edit.dev(),
                after_edit.ino(),
                after_edit.len(),
                after_edit.modified()?
            ),
            (
                before_edit.dev(),
                before_edit.ino(),
                before_edit.len(),
                mtime
            )
        );
        if (after_edit.ctime(), after_edit.ctime_nsec())
            != (before_edit.ctime(), before_edit.ctime_nsec())
        {
            break;
        }
        ensure!(
            start.elapsed() < Duration::from_secs(2),
            "fixture filesystem never changed ctime"
        );
        thread::sleep(Duration::from_millis(12));
    }
    assert!(b.source.revalidate_at(&live).is_err());
    Ok(())
}

#[test]
fn failed_fresh_probe_never_falls_back_to_old_cached_success() -> Result<()> {
    let tools = MediaTools::discover()?;
    let stop = AtomicBool::new(false);
    let dir = tempfile::tempdir()?;
    let live = dir.path().join("original.wav");
    let empty_container = dir.path().join("invalid.wav");
    materialize(&live, 48_000, 606)?;
    assert_eq!(tools.probe_audio(&live)?.1, 6000);
    let old = fs::metadata(&live)?;
    File::create(&empty_container)?.set_len(old.len())?; // not a real WAV stream
    mirror_mtime(&empty_container, old.modified()?)?;
    fs::rename(&empty_container, &live)?;
    identical_old_cache_key_but_new_inode(&old, &fs::metadata(&live)?)?;
    let reviewed = decode_rhythm_audio_reviewed(&tools, &live, 400, 440, &stop).unwrap_err();
    assert!(
        format!("{reviewed:#}").contains("Could not read audio"),
        "{reviewed:#}"
    );
    let legacy = decode_rhythm_audio(&tools, &live, 400, 440, &stop).unwrap_err();
    assert!(
        format!("{legacy:#}").contains("Could not decode Rhythm audio"),
        "old cache should still get as far as FFmpeg: {legacy:#}"
    );
    Ok(())
}

const WATCH_CHILD: &str = "KADRS_W3_TEST_RHYTHM_DECODE_CHILD";
const TEST_NAME: &str = "guarded_refuses_replacement_after_real_decode_has_emitted_samples";
const START_MS: u64 = 217;
const STOP_MS: u64 = 3549;
const A_SEED: u32 = 614;

fn discover_probe(ffmpeg: &Path) -> Result<PathBuf> {
    let adjacent = ffmpeg.with_file_name("ffprobe");
    if adjacent.is_file() {
        return Ok(adjacent.canonicalize()?);
    }
    let path = std::env::var_os("PATH").context("FFprobe PATH unavailable")?;
    std::env::split_paths(&path)
        .map(|p| p.join("ffprobe"))
        .find(|f| f.is_file())
        .context("No local FFprobe for the deterministic test child")?
        .canonicalize()
        .map_err(Into::into)
}

#[test]
fn guarded_refuses_replacement_after_real_decode_has_emitted_samples() -> Result<()> {
    if let Some(input) = std::env::var_os(WATCH_CHILD) {
        let tools = MediaTools::discover()?;
        let stop = AtomicBool::new(false);
        let err = decode_rhythm_audio_reviewed(&tools, Path::new(&input), START_MS, STOP_MS, &stop)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Rhythm original changed during audio decode"),
            "real replacement was not a post-decode stale refusal: {err:#}"
        );
        return Ok(());
    }
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let live = dir.path().join("started as A.wav");
    let replaced = dir.path().join("now B.wav");
    materialize(&live, 48_000, A_SEED)?;
    materialize(&replaced, 48_000, 777)?;
    let stamp = fs::metadata(&live)?;
    mirror_mtime(&replaced, stamp.modified()?)?;
    identical_old_cache_key_but_new_inode(&stamp, &fs::metadata(&replaced)?)?;
    let tool_dir = dir.path().join("isolated-tools");
    fs::create_dir(&tool_dir)?;
    symlink(discover_probe(tools.ffmpeg())?, tool_dir.join("ffprobe"))?;
    let wrapper = tool_dir.join("ffmpeg");
    fs::write(
        &wrapper,
        br#"#!/bin/bash
set -euo pipefail
if [[ "$1" == '-version' ]]; then exec "$KADRS_W3_STOCK_FFMPEG" "$@"; fi
"$KADRS_W3_STOCK_FFMPEG" "$@" | (
    dd iflag=fullblock bs=4096 count=1 status=none of="$KADRS_W3_FIRST_PCM"
    [[ $(wc -c < "$KADRS_W3_FIRST_PCM") == 4096 ]]
    cat "$KADRS_W3_FIRST_PCM"
    : > "$KADRS_W3_READY"
    for ((i=0;i<1500;i++)); do
        if [[ -e "$KADRS_W3_PROCEED" ]]; then exec cat; fi
        sleep 0.01
    done
    exit 97
)
"#,
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let first = dir.path().join("first decoded bytes.f32");
    let ready = dir.path().join("real first PCM delivered");
    let proceed = dir.path().join("replacement complete");
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env("FFMPEG_DIR", tool_dir)
        .env("KADRS_W3_STOCK_FFMPEG", tools.ffmpeg())
        .env("KADRS_W3_FIRST_PCM", &first)
        .env("KADRS_W3_READY", &ready)
        .env("KADRS_W3_PROCEED", &proceed)
        .env(WATCH_CHILD, &live)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        if child.try_wait()?.is_some() {
            let out = child.wait_with_output()?;
            bail!(
                "test child ended before real first PCM: {} {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out waiting for the real first PCM block");
        }
        thread::sleep(Duration::from_millis(12));
    }
    let bytes = fs::read(&first);
    let swapped = fs::rename(&replaced, &live);
    let released = fs::write(&proceed, b"allow remaining PCM to drain");
    let child_output = child.wait_with_output()?;
    swapped?;
    released?;
    let bytes = bytes?;
    assert_eq!(bytes.len(), 4096);
    for (i, pair) in bytes.chunks_exact(8).enumerate() {
        let bits = [
            u32::from_le_bytes(pair[..4].try_into()?),
            u32::from_le_bytes(pair[4..].try_into()?),
        ];
        assert_eq!(
            bits,
            sample(START_MS as u32 * 48 + i as u32, A_SEED).map(f32::to_bits)
        );
    }
    identical_old_cache_key_but_new_inode(&stamp, &fs::metadata(&live)?)?;
    assert!(
        child_output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child_output.stdout),
        String::from_utf8_lossy(&child_output.stderr)
    );
    // Still-current follow-up is not globally blocked by the old refused receipt.
    let b = decode_rhythm_audio_reviewed(
        &tools,
        &live,
        START_MS,
        START_MS + 1,
        &AtomicBool::new(false),
    )?;
    assert_eq!(
        b.frames[0].map(f32::to_bits),
        sample(START_MS as u32 * 48, 777).map(f32::to_bits)
    );
    b.source.revalidate_at(&live)?;
    Ok(())
}
