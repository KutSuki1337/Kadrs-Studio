//! Offline Auto Captions dispatch. The product never installs code or model
//! files, consults PATH for recognizers, or passes editor content to a shell.

use crate::auto_caption::{Language, RecognizedCue};
use anyhow::{bail, ensure, Context, Result};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[path = "../tools/kadrs-asr/src/wire.rs"]
mod wire;

const MAX_STDERR_BYTES: usize = 24 * 1024;
const ASR_TIMEOUT: Duration = Duration::from_secs(170);
const POLL: Duration = Duration::from_millis(20);
static RUNNING: AtomicBool = AtomicBool::new(false);

pub const LOCAL_MODEL_NAME: &str = wire::MODEL_NAME;
pub const LOCAL_MODEL_REVISION: &str = wire::MODEL_REVISION;

pub fn recognize_local(
    model: &Path,
    wave: &Path,
    language: Language,
    cancel: &AtomicBool,
) -> Result<Vec<RecognizedCue>> {
    check_cancel(cancel)?;
    ensure!(
        RUNNING
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok(),
        "Локальное распознавание уже выполняется"
    );
    let _job = RunningJob;
    let model = model_directory(model)?;
    let wave = local_regular(wave).context("Не найден локальный WAV для распознавания")?;
    let mut input = File::open(&wave)?;
    let mut header = [0; 44];
    input
        .read_exact(&mut header)
        .context("WAV для распознавания недоступен или неполный")?;
    let frames = wire::verify_wave_header(&header, input.metadata()?.len())?;
    drop(input);
    let executable = asr_executable()?;
    let language = match language {
        Language::Ru => "ru",
        Language::En => "en",
    };
    let mut scratch_builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch_builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = scratch_builder
        .tempdir()
        .context("Не удалось создать временную папку распознавания")?;
    let mut process = crate::media::command(&executable);
    process
        .arg("--recognize-v1")
        .args(["--language", language, "--model-dir"])
        .arg(&model)
        .arg("--wave")
        .arg(&wave)
        .current_dir(scratch.path())
        .env_clear()
        .env("RAYON_NUM_THREADS", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    check_cancel(cancel)?;
    let output = run(process, cancel)?;
    let rows = wire::verify_result(&output, frames)
        .context("Повреждён ответ локального распознавателя")?;
    check_cancel(cancel)?;
    Ok(rows
        .into_iter()
        .map(|row| RecognizedCue {
            start_ms: row.start_ms,
            end_ms: row.end_ms,
            text: row.text,
        })
        .collect())
}

/// Only a direct absolute operator choice or the application directory. In
/// particular, the project/model folder, cwd, and PATH are not executable roots.
/// KADRS_ASR_BIN is an explicit process-launch override for maintainers/build QA,
/// not a project setting. Installing a binary there is an act of code trust.
fn asr_executable() -> Result<PathBuf> {
    let name = OsStr::new(if cfg!(windows) {
        "kadrs-asr.exe"
    } else {
        "kadrs-asr"
    });
    let override_path = if cfg!(debug_assertions) {
        std::env::var_os("KADRS_ASR_BIN")
    } else {
        None
    };
    let candidate = match override_path {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?
            .parent()
            .context("Не найдена папка приложения")?
            .join(name),
    };
    ensure!(
        candidate.file_name() == Some(name),
        "Укажите проверенный локальный исполняемый файл kadrs-asr"
    );
    let binary = local_regular(&candidate)
        .context("Распознаватель kadrs-asr не установлен рядом с приложением")?;
    let mut magic = [0; 4];
    File::open(&binary)?.read_exact(&mut magic)?;
    #[cfg(target_os = "linux")]
    ensure!(
        magic == *b"\x7fELF",
        "kadrs-asr должен быть нативным исполняемым файлом"
    );
    #[cfg(target_os = "windows")]
    ensure!(
        &magic[..2] == b"MZ",
        "kadrs-asr должен быть нативным исполняемым файлом"
    );
    #[cfg(target_os = "macos")]
    ensure!(
        matches!(
            magic,
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
                | [0xca, 0xfe, 0xba, 0xbf]
        ),
        "kadrs-asr должен быть нативным исполняемым файлом"
    );
    Ok(binary)
}

fn model_directory(path: &Path) -> Result<PathBuf> {
    ensure!(
        is_local_absolute(path),
        "Выберите локальную папку модели {LOCAL_MODEL_NAME}"
    );
    ensure!(
        fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()),
        "Не найдена локальная папка модели {LOCAL_MODEL_NAME}"
    );
    let canonical = path.canonicalize()?;
    ensure!(
        is_local_absolute(&canonical),
        "Укажите папку на локальном диске"
    );
    for (name, bytes, _) in wire::MODEL_FILES {
        let path = canonical.join(name);
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("В папке модели нет файла {name}"))?;
        ensure!(
            meta.is_file() && meta.len() == bytes,
            "Модель содержит неверный локальный файл {name}"
        );
    }
    // The Rust worker independently hashes all bytes before its native loader
    // sees them; this is only an early completeness/regular-file check.
    Ok(canonical)
}

fn local_regular(path: &Path) -> Result<PathBuf> {
    ensure!(
        is_local_absolute(path),
        "Допускаются только абсолютные локальные пути"
    );
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "Ожидается обычный локальный файл"
    );
    let canonical = path.canonicalize()?;
    ensure!(
        is_local_absolute(&canonical),
        "Укажите файл на локальном диске"
    );
    Ok(canonical)
}

fn is_local_absolute(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    }
    #[cfg(not(windows))]
    true
}

struct RunningJob;
impl Drop for RunningJob {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Распознавание отменено");
    Ok(())
}

// Opt-in tests observe the actual Command child directly. Some supervised
// Linux environments restrict /proc task children or exe introspection.
#[cfg(test)]
static TEST_CHILD_STARTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static TEST_CHILD_KILLED_AND_REAPED: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _reaped = self.0.wait();
        #[cfg(test)]
        if _killed.is_ok() && _reaped.is_ok_and(|status| !status.success()) {
            TEST_CHILD_KILLED_AND_REAPED.store(self.0.id(), Ordering::Release);
        }
    }
}

fn run(mut command: std::process::Command, cancel: &AtomicBool) -> Result<Vec<u8>> {
    let exceeded = AtomicBool::new(false);
    let timeout = Instant::now() + ASR_TIMEOUT;
    thread::scope(|scope| {
        let mut child = ChildGuard(
            command
                .spawn()
                .context("Не запустился локальный kadrs-asr")?,
        );
        #[cfg(test)]
        TEST_CHILD_STARTED.store(child.0.id(), Ordering::Release);
        let out = child
            .0
            .stdout
            .take()
            .context("Не найден поток результата")?;
        let err = child
            .0
            .stderr
            .take()
            .context("Не найден поток диагностики")?;
        let read_stdout = thread::Builder::new().spawn_scoped(scope, || {
            bounded_read(out, wire::MAX_RESULT_BYTES, &exceeded)
        })?;
        let read_stderr = thread::Builder::new()
            .spawn_scoped(scope, || bounded_read(err, MAX_STDERR_BYTES, &exceeded))?;
        let status: ExitStatus = loop {
            check_cancel(cancel)?;
            ensure!(
                Instant::now() < timeout,
                "Превышено время локального распознавания"
            );
            ensure!(
                !exceeded.load(Ordering::Relaxed),
                "Слишком большой вывод локального распознавателя"
            );
            if let Some(status) = child.0.try_wait()? {
                break status;
            }
            thread::sleep(POLL);
        };
        // At this point the trusted Rust executable has exited and has no
        // grandchildren or other processes which could hold the pipes open.
        let stdout = read_stdout
            .join()
            .map_err(|_| anyhow::anyhow!("Поток результата остановился"))??;
        let stderr = read_stderr
            .join()
            .map_err(|_| anyhow::anyhow!("Поток диагностики остановился"))??;
        ensure!(
            !exceeded.load(Ordering::Relaxed),
            "Слишком большой вывод локального распознавателя"
        );
        check_cancel(cancel)?;
        if !status.success() {
            let error: String = String::from_utf8_lossy(&stderr)
                .chars()
                .filter(|c| !c.is_control() || c.is_whitespace())
                .take(500)
                .collect();
            bail!(
                "Локальный распознаватель завершился с ошибкой ({status}): {}",
                error.trim()
            );
        }
        Ok(stdout)
    })
}

fn bounded_read(mut reader: impl Read, limit: usize, exceeded: &AtomicBool) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            return Ok(bytes);
        }
        let keep = n.min(limit - bytes.len());
        bytes.extend_from_slice(&buffer[..keep]);
        if keep < n {
            exceeded.store(true, Ordering::Relaxed);
            // Keep the receiver live until the process is killed/reaped or
            // exits; draining never increases retained bytes above limit.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_pipes_retain_only_the_prefix() {
        let marked = AtomicBool::new(false);
        let bytes = bounded_read(&[b'a'; 75][..], 64, &marked).unwrap();
        assert_eq!(bytes, [b'a'; 64]);
        assert!(marked.load(Ordering::Relaxed));
    }

    #[test]
    fn wire_rejects_bad_clock_version_control_text_and_overlap() {
        let usage = |version, rows: &str| {
            format!(
                r#"{{"version":{version},"engine":"{}","rows":{rows}}}"#,
                wire::ENGINE
            )
        };
        let valid = r#"[{"start_ms":0,"end_ms":40,"text":"Привет"}]"#;
        assert_eq!(
            wire::verify_result(usage(1, valid).as_bytes(), 640).unwrap()[0].text,
            "Привет"
        );
        assert!(wire::verify_result(usage(2, valid).as_bytes(), 640).is_err());
        assert!(wire::verify_result(usage(1, valid).as_bytes(), 639).is_err());
        let overlap =
            r#"[{"start_ms":0,"end_ms":40,"text":"a"},{"start_ms":39,"end_ms":41,"text":"b"}]"#;
        assert!(wire::verify_result(usage(1, overlap).as_bytes(), 800).is_err());
        let control = r#"[{"start_ms":0,"end_ms":40,"text":"\u0000"}]"#;
        assert!(wire::verify_result(usage(1, control).as_bytes(), 640).is_err());
    }
}

#[cfg(test)]
#[path = "auto_caption_engine_real_test.rs"]
mod real_test;
