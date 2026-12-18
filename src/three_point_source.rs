//! Transient, local source proof and one-frame reader for 3-point overwrite.
//! The exact CFR admission and selected streams are shared with Native V1.

use crate::{
    foundation::clock::FrameRate,
    media::{checked_output_with_cancel, command, local_file, MediaTools},
    model::Media,
    precision_probe::{authenticate_cached, VerifiedCfrSource, MAX_SOURCE_PIXELS},
};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const WIDTH_LIMIT: u32 = 960;
const HEIGHT_LIMIT: u32 = 540;
const PPM_HEADER_LIMIT: usize = 64;
const STILL_LIMIT: usize = WIDTH_LIMIT as usize * HEIGHT_LIMIT as usize * 3 + PPM_HEADER_LIMIT;
const STILL_TIMEOUT: Duration = Duration::from_secs(35);

/// The complete selected video stream passed precision admission. This is
/// an in-memory witness for the original, not a portable identifier.
#[derive(Clone, Debug)]
pub struct SourceProof {
    source: VerifiedCfrSource,
    identity: Arc<Handle>,
}

/// One physically decoded RGB24 display picture with its source PTS clock.
/// Large/rotated/anamorphic pictures are fitted inside a bounded preview.
#[derive(Debug)]
pub struct SourceStill {
    pub ordinal: u64,
    pub pts: i64,
    pub tb_num: u32,
    pub tb_den: u32,
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

impl SourceProof {
    pub fn verify(
        tools: &MediaTools,
        media: &Media,
        fps: u32,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        check_cancel(cancel)?;
        ensure!(
            matches!(fps, 24 | 60 | 120),
            "Трёхточечная замена требует исходник на сетке 24, 60 или 120 кадр/с"
        );
        let (path, _) = local_file(&media.path)?;
        let identity = Handle::from_path(&path).context("Не удалось опознать файл исходника")?;
        let source = authenticate_cached(tools, media, FrameRate::new(fps, 1)?, cancel)?;
        ensure!(
            source.path() == path
                && source.decoded_timing().is_some()
                && Handle::from_path(&path)? == identity,
            "Исходник изменился во время проверки кадров"
        );
        let proof = Self {
            source,
            identity: Arc::new(identity),
        };
        proof.revalidate(media)?;
        check_cancel(cancel)?;
        Ok(proof)
    }

    pub fn fps(&self) -> u32 {
        self.source.integer_fps()
    }

    pub fn frame_count(&self) -> u64 {
        // Only verify constructs SourceProof, with a completed timing proof.
        self.source.decoded_timing().expect("verified CFR timing").0
    }

    pub fn revalidate(&self, media: &Media) -> Result<()> {
        self.source.revalidate_media(media)?;
        self.revalidate_identity()
    }

    /// Check the currently witnessed disk objects, not just path spelling.
    /// A moved, replaced or stale original is an error, not merely unequal.
    pub fn same_file(&self, other: &Self) -> Result<bool> {
        self.revalidate_original()?;
        other.revalidate_original()?;
        Ok(self.identity == other.identity)
    }

    pub fn read_frame(
        &self,
        tools: &MediaTools,
        ordinal: u64,
        cancel: &AtomicBool,
    ) -> Result<SourceStill> {
        check_cancel(cancel)?;
        let (count, tick_step, time_base) = self
            .source
            .decoded_timing()
            .context("Нет доказанного исходного кадрового времени")?;
        ensure!(
            ordinal < count,
            "Исходный кадр {ordinal} вне проверенного диапазона 0..{count}"
        );
        let pts = ordinal
            .checked_mul(tick_step)
            .and_then(|ticks| i64::try_from(ticks).ok())
            .context("Переполнение исходной метки PTS")?;
        // select expressions operate in f64. The precision clock and proof
        // duration are bounded well below this exact integer threshold.
        ensure!(pts < (1_i64 << 53), "Исходная метка PTS слишком велика");
        let (tb_num, tb_den) = (time_base.numerator(), time_base.denominator());
        self.revalidate_original()?;

        // Match ordinal AND actual input PTS in its own time base; don't
        // rescale to an output clock first, seek approximately, or use DTS.
        // trim avoids decoding the rest of the original on a mismatch. Scale
        // after select, so no queue of resized frames and only one RGB image.
        let graph = format!(
            "trim=end_frame={},select='eq(n,{ordinal})*eq(pts,{pts})*eq(TB,{tb_num}/{tb_den})',\
             scale=w='max(1,round(min(iw,min({WIDTH_LIMIT},min(ih,{HEIGHT_LIMIT})*dar))))':\
             h='max(1,min({HEIGHT_LIMIT},round(ow/dar)))':flags=bilinear,setsar=1,format=rgb24",
            ordinal + 1,
        );
        let mut ffmpeg = command(tools.ffmpeg());
        ffmpeg
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-xerror",
                "-copyts",
                "-filter_threads",
                "1",
                "-threads",
                "1",
                "-reinit_filter",
                "0",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov",
                "-enable_drefs",
                "0",
                "-use_absolute_path",
                "0",
                "-max_alloc",
                "67108864",
                "-max_pixels",
                &MAX_SOURCE_PIXELS.to_string(),
                "-max_streams",
                "32",
                "-probesize",
                "8388608",
                "-analyzeduration",
                "5000000",
                "-err_detect",
                "explode",
                "-i",
            ])
            .arg(self.source.path())
            .args([
                "-map",
                &format!("0:{}", self.source.streams().0),
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &graph,
                "-frames:v",
                "1",
                "-fps_mode",
                "passthrough",
                "-c:v",
                "ppm",
                "-threads:v",
                "1",
                "-f",
                "image2pipe",
                "pipe:1",
            ]);
        let data = checked_output_with_cancel(
            ffmpeg,
            "Исходный кадр FFmpeg",
            STILL_LIMIT,
            STILL_TIMEOUT,
            Some(cancel),
        )?;
        let (width, height, rgb) = take_ppm(data).with_context(|| {
            format!("Нет точного исходного кадра {ordinal} с PTS {pts} ({tb_num}/{tb_den})")
        })?;
        self.revalidate_original()?;
        check_cancel(cancel)?;
        Ok(SourceStill {
            ordinal,
            pts,
            tb_num,
            tb_den,
            width,
            height,
            rgb,
        })
    }

    fn revalidate_original(&self) -> Result<()> {
        self.source.revalidate()?;
        self.revalidate_identity()
    }

    fn revalidate_identity(&self) -> Result<()> {
        ensure!(
            Handle::from_path(self.source.path())? == *self.identity,
            "Проверенный оригинал заменён"
        );
        Ok(())
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка или чтение исходного кадра отменены"
    );
    Ok(())
}

/// Accept exactly the encoder's binary PPM header, then move its RGB payload
/// down in the same allocation. Image data may itself begin with whitespace.
fn take_ppm(mut data: Vec<u8>) -> Result<(u32, u32, Vec<u8>)> {
    let (width, height, header) = {
        let cap = data.len().min(PPM_HEADER_LIMIT);
        let mut fields = data[..cap].splitn(4, |&byte| byte == b'\n');
        ensure!(fields.next() == Some(b"P6"), "FFmpeg не вернул RGB24");
        let extent = fields.next().context("Нет размера исходного кадра")?;
        let text = std::str::from_utf8(extent)?;
        let (w, h) = text
            .split_once(' ')
            .context("Нет размера исходного кадра")?;
        let bounded = |value: &str, max| -> Result<u32> {
            ensure!(
                !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()),
                "Некорректный размер исходного кадра"
            );
            let value = value.parse::<u32>()?;
            ensure!((1..=max).contains(&value), "Превышен размер кадра");
            Ok(value)
        };
        ensure!(
            fields.next() == Some(b"255") && fields.next().is_some(),
            "Некорректный заголовок RGB24"
        );
        (
            bounded(w, WIDTH_LIMIT)?,
            bounded(h, HEIGHT_LIMIT)?,
            extent.len() + 8, // "P6\n" + extent + "\n255\n"
        )
    };
    let bytes = width as usize * height as usize * 3;
    ensure!(
        data.len() == header + bytes,
        "Неполный или избыточный исходный кадр RGB24"
    );
    data.copy_within(header.., 0);
    data.truncate(bytes);
    Ok((width, height, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    fn fixture(tools: &MediaTools, path: &Path, fps: u32) -> Result<()> {
        // Stream 0 is intentionally a red non-default decoy. Stream 1 has
        // spatial/temporal content and B-frames; AAC is the third stream.
        let result = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=red:s=96x54:r={fps}:d=2"),
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=s=96x54:r={fps}:d=2"),
                "-f",
                "lavfi",
                "-i",
                "sine=f=613:r=48000:d=2",
                "-map",
                "0:v",
                "-map",
                "1:v",
                "-map",
                "2:a",
                "-disposition:v:0",
                "0",
                "-disposition:v:1",
                "default",
                "-c:v",
                "libx264",
                "-x264-params",
                "keyint=1000:min-keyint=1000:scenecut=0:bframes=3",
                "-threads:v",
                "1",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-video_track_timescale",
                &(fps * 1000).to_string(),
            ])
            .arg(path)
            .output()?;
        ensure!(
            result.status.success(),
            "Could not create source fixture: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(())
    }

    #[test]
    fn native_stills_match_full_sequential_original_decode_at_24_60_120() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        for fps in [24, 60, 120] {
            let path = temp.path().join(format!("source-{fps}.mp4"));
            fixture(&tools, &path, fps)?;
            let media = tools.probe(&path)?;
            assert!(media.has_audio);
            let proof = SourceProof::verify(&tools, &media, fps, &cancel)?;
            let frames = u64::from(fps);
            assert_eq!(proof.fps(), fps);
            assert_eq!(proof.frame_count(), 2 * frames);
            assert_eq!(proof.source.streams(), (1, Some(2)));

            // No seek, trim, select or scale filter in the independent
            // byte oracle: read ordinary original stream 1 in full order.
            let expected = command(tools.ffmpeg())
                .args(["-nostdin", "-v", "error", "-filter_threads", "1", "-i"])
                .arg(&path)
                .args([
                    "-map",
                    "0:1",
                    "-an",
                    "-pix_fmt",
                    "rgb24",
                    "-fps_mode",
                    "passthrough",
                    "-c:v",
                    "rawvideo",
                    "-threads:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .output()?;
            assert!(expected.status.success());
            let bytes = 96 * 54 * 3;
            assert_eq!(expected.stdout.len(), 2 * frames as usize * bytes);
            for ordinal in [0, 1, frames - 1, frames, frames + 1, 2 * frames - 1] {
                let still = proof.read_frame(&tools, ordinal, &cancel)?;
                assert_eq!(
                    (still.ordinal, still.pts, still.tb_num, still.tb_den),
                    (ordinal, ordinal as i64 * 1000, 1, fps * 1000)
                );
                assert_eq!((still.width, still.height), (96, 54));
                let at = ordinal as usize * bytes;
                assert_eq!(
                    still.rgb,
                    expected.stdout[at..at + bytes],
                    "{fps}/{ordinal}"
                );
            }
            assert!(proof.read_frame(&tools, 2 * frames, &cancel).is_err());
            assert!(proof.read_frame(&tools, 0, &AtomicBool::new(true)).is_err());
            assert!(SourceProof::verify(&tools, &media, 30, &cancel).is_err());
            let mut wrong_audio = media.clone();
            wrong_audio.has_audio = false;
            assert!(proof.revalidate(&wrong_audio).is_err());
            assert!(SourceProof::verify(&tools, &wrong_audio, fps, &cancel).is_err());
        }
        Ok(())
    }

    #[test]
    fn proof_distinguishes_alias_from_distinct_copy_and_refuses_replaced_file() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        let path = temp.path().join("original.mov");
        let alias = temp.path().join("hard-link.mov");
        let copy = temp.path().join("independent.mov");
        fixture(&tools, &path, 24)?;
        fs::hard_link(&path, &alias)?;
        fs::copy(&path, &copy)?;
        let a = SourceProof::verify(&tools, &tools.probe(&path)?, 24, &cancel)?;
        let b = SourceProof::verify(&tools, &tools.probe(&alias)?, 24, &cancel)?;
        let c = SourceProof::verify(&tools, &tools.probe(&copy)?, 24, &cancel)?;
        assert!(a.same_file(&b)?);
        assert!(b.same_file(&a)?);
        assert!(!a.same_file(&c)?);
        #[cfg(unix)]
        {
            let sym = temp.path().join("symlink.mov");
            std::os::unix::fs::symlink(&path, &sym)?;
            let sym = SourceProof::verify(&tools, &tools.probe(&sym)?, 24, &cancel)?;
            assert!(a.same_file(&sym)?);
        }
        let old = temp.path().join("same-bytes-new-identity.mov");
        fs::copy(&copy, &old)?;
        fs::remove_file(&copy)?;
        fs::rename(old, copy)?;
        assert!(c.read_frame(&tools, 0, &cancel).is_err());
        assert!(a.same_file(&c).is_err());
        assert!(a.read_frame(&tools, 0, &cancel).is_ok());
        Ok(())
    }

    #[test]
    fn exact_ppm_payload_can_start_with_whitespace_but_not_omit_or_add_bytes() {
        let data = b"P6\n1 1\n255\n \n\t";
        assert_eq!(take_ppm(data.to_vec()).unwrap(), (1, 1, b" \n\t".to_vec()));
        assert!(take_ppm(data[..data.len() - 1].to_vec()).is_err());
        assert!(take_ppm([data.as_slice(), b"X"].concat()).is_err());
        assert!(take_ppm(b"P6\n961 1\n255\nRGB".to_vec()).is_err());
        assert!(take_ppm(b"P6\n1 1\n256\nRGB".to_vec()).is_err());
    }
}
