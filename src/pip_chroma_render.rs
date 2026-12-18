//! Local scalar key on one proved native V2 raster. The existing PiP
//! color path remains the color source; the RGB key computes alpha only.
//! Both legs share the same decoded original and exact source-frame trim.

use crate::{
    effects::Mask,
    foundation::clock::FrameRate,
    media::{checked_output_with_cancel, command, MediaTools, SDR_LUT_TO_RGB24},
    pip_chroma::PipChromaKey,
    precision_probe::{authenticate_sdr_lut, VerifiedCfrSource},
    timeline::Overlay,
};
use anyhow::{ensure, Context, Result};
use std::{
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const MAX_WORK: u128 = 200_000_000;
const MAX_CLIP_MS: u64 = 12_000;
const FULL_SCALAR: &str =
    "setparams=range=full:colorspace=unknown:color_primaries=unknown:color_trc=unknown";
const ALPHA_BRIDGE: &str =
    "zscale=w=iw:h=ih:matrixin=input:matrix=input:rangein=input:range=input,format=gray";

/// Live selected original for the prospective authored Color Key. A
/// cheap late check before Apply/export matches the same held source;
/// this is neither serialized nor a content hash.
#[derive(Debug)]
pub struct PipChromaSourceWitness {
    original: VerifiedCfrSource,
    pub(super) id: u64,
    pub(super) start: u64,
    pub(super) end: u64,
    seek_second: u64,
    skip: u64,
    frames: u64,
    fps: u32,
    key_filter: String,
    rectangle_multiplier: Option<String>,
}

impl PipChromaSourceWitness {
    pub fn revalidate(&self) -> Result<()> {
        self.original
            .revalidate()
            .context("Исходник цветового ключа SDR изменился после проверки")
    }

    pub(super) fn inspect(
        tools: &MediaTools,
        clip: &Overlay,
        key: &PipChromaKey,
        rectangle: Option<Mask>,
        fps: u32,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        canceled(cancel)?;
        ensure!(
            clip.id == key.clip_id
                && matches!(fps, 24 | 60 | 120)
                && (1..=MAX_CLIP_MS).contains(&clip.duration_ms()),
            "Цветовой ключ SDR требует выбранный обычный PiP 24/60/120 не длиннее 12 секунд"
        );
        let key_filter = key.ffmpeg_rgb_filter()?;
        let rectangle_multiplier = rectangle
            .map(|mask| mask.pip_chroma_rectangle_multiplier())
            .transpose()?;
        let (first, finish, frames) = source_interval(clip, fps)?;
        let start = ordinal(clip.start_ms, fps)?;
        let end = start
            .checked_add(frames)
            .context("Переполнение интервала цветового ключа SDR")?;
        require_filters(tools, cancel)?;
        let original = authenticate_sdr_lut(tools, &clip.media, FrameRate::new(fps, 1)?, cancel)
            .context("Цветовой ключ SDR: не подтверждён исходный CFR H.264 BT.709 TV")?;
        let (count, step, tb) = original
            .decoded_timing()
            .context("Цветовой ключ SDR: нет подтверждённого исходного кадрового такта")?;
        ensure!(
            finish <= count
                && step > 0
                && u128::from(step) * u128::from(tb.numerator()) * u128::from(fps)
                    == u128::from(tb.denominator()),
            "Цветовой ключ SDR: исходная обрезка выходит за пределы подтверждённых кадров"
        );
        let (w, h) = original
            .decoded_raster()
            .context("Нет исходного растра цветового ключа SDR")?;
        ensure!(
            (2..=1920).contains(&w)
                && (2..=1080).contains(&h)
                && u128::from(w) * u128::from(h) * u128::from(frames) <= MAX_WORK,
            "Цветовой ключ SDR: до 1920×1080 и 200 млн исходных пиксель-кадров; укоротите слой или выберите меньший исходник"
        );
        original
            .revalidate_media(&clip.media)
            .context("Исходник цветового ключа SDR изменился")?;
        canceled(cancel)?;
        Ok(Self {
            original,
            id: key.clip_id,
            start,
            end,
            seek_second: first / u64::from(fps),
            skip: first % u64::from(fps),
            frames,
            fps,
            key_filter,
            rectangle_multiplier,
        })
    }

    /// One independent input from the verified original. The accurate seek
    /// is an integer second on the proved zero-origin CFR clock. FFmpeg
    /// resets the input timestamp; trim its exact integer-frame remainder
    /// before running any pixel work. No tpad or synthetic fps resampling.
    pub(super) fn add_input(&self, command: &mut Command, next: &mut usize) -> usize {
        let index = *next;
        *next += 1;
        command
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov",
                "-enable_drefs",
                "0",
                "-use_absolute_path",
                "0",
                "-ignore_editlist",
                "0",
                "-advanced_editlist",
                "1",
                "-max_pixels",
                "2088960",
                "-max_streams",
                "32",
                "-threads",
                "1",
                "-err_detect",
                "explode",
                "-accurate_seek",
                "-noautorotate",
                "-ss",
                &self.seek_second.to_string(),
                "-i",
            ])
            .arg(self.original.path());
        index
    }

    /// Use exactly the same fit expressions and legacy slot colors as an
    /// ordinary static PiP. Only the second leg determines coverage, after
    /// explicit native-raster transfer to full-range, encoded BT.709 RGB8.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn append_layer(
        &self,
        graph: &mut Vec<String>,
        input: usize,
        i: usize,
        fit_w: u32,
        fit_h: u32,
        opacity: f32,
    ) {
        let stream = self.original.streams().0;
        let fps = self.fps;
        let fit = format!(
            "scale=w='max(2,trunc(min({fit_w},{fit_h}*dar)/2)*2)':h='max(2,trunc(min({fit_h},{fit_w}/dar)/2)*2)'"
        );
        let from = self.skip;
        let stop = from + self.frames;
        graph.push(format!(
            "[{input}:{stream}]trim=start_frame={from}:end_frame={stop},settb=expr=1/{fps},setpts=N,split[pip_color{i}][pip_mask_source{i}]"
        ));
        graph.push(format!(
            "[pip_color{i}]{fit},setsar=1,format=rgba,colorchannelmixer=aa={opacity},format=yuva420p,split[pip_draw{i}][pip_opacity_source{i}]"
        ));
        graph.push(format!(
            "[pip_opacity_source{i}]alphaextract,{FULL_SCALAR}[pip_opacity{i}]"
        ));
        graph.push(format!(
            "[pip_mask_source{i}]{SDR_LUT_TO_RGB24},format=rgba,{},alphaextract,{FULL_SCALAR},{fit}:in_range=full:out_range=full,format=gray,setsar=1[pip_mask{i}]",
            self.key_filter
        ));
        // Both alpha inputs encode scalar coverage 0..255, not display
        // luma. Keeping this bridge identity preserves the old draw path
        // even when the canvas uses BT.709 or full range.
        if let Some(multiplier) = &self.rectangle_multiplier {
            // Keep the old rounded key-opacity byte Q, then multiply it by
            // continuous M at the actual fitted pixel center. Nearest
            // samples the very same alpha cell even at the right/bottom
            // edge. Gray pins this operation to coverage, not YUV luma.
            graph.push(format!(
                "[pip_opacity{i}][pip_mask{i}]blend=all_expr='floor((A*B+127)/255)':shortest=1:eof_action=endall:repeatlast=0,format=gray,geq=lum_expr='floor(p(X,Y)*({multiplier})+0.5)':interpolation=nearest,format=gray,{ALPHA_BRIDGE}[pip_alpha{i}]"
            ));
        } else {
            graph.push(format!(
                "[pip_opacity{i}][pip_mask{i}]blend=all_expr='floor((A*B+127)/255)':shortest=1:eof_action=endall:repeatlast=0,{ALPHA_BRIDGE}[pip_alpha{i}]"
            ));
        }
        let start = self.start;
        graph.push(format!(
            "[pip_draw{i}][pip_alpha{i}]alphamerge=shortest=1:eof_action=endall:repeatlast=0,format=yuva420p,setpts=PTS+{start}[layer{i}]"
        ));
    }
}

pub(super) fn check_rectangle_work(clip: &Overlay, fps: u32, fit_w: u32, fit_h: u32) -> Result<()> {
    let (_, _, frames) = source_interval(clip, fps)?;
    ensure!(
        u128::from(fit_w) * u128::from(fit_h) * u128::from(frames) <= MAX_WORK,
        "Цветовой ключ SDR с прямоугольной маской: до 200 млн пиксель-кадров после вписывания; укоротите или уменьшите слой либо снизьте разрешение"
    );
    Ok(())
}

fn source_interval(clip: &Overlay, fps: u32) -> Result<(u64, u64, u64)> {
    let first = ordinal(clip.in_ms, fps)?;
    let finish = ordinal(clip.out_ms, fps)?;
    let frames = finish
        .checked_sub(first)
        .context("Неверный исходный интервал цветового ключа SDR")?;
    ensure!(frames != 0, "В интервале цветового ключа SDR нет кадров");
    Ok((first, finish, frames))
}

fn ordinal(ms: u64, fps: u32) -> Result<u64> {
    let n = u128::from(ms) * u128::from(fps);
    ensure!(
        n % 1000 == 0,
        "Граница цветового ключа SDR не совпадает с исходным кадровым тактом"
    );
    Ok(u64::try_from(n / 1000)?)
}

fn require_filters(tools: &MediaTools, cancel: &AtomicBool) -> Result<()> {
    tools
        .require_track_matte_filters(cancel)
        .context("Цветовой ключ SDR требует zscale для точной альфа-композиции")?;
    let mut probe = command(tools.ffmpeg());
    probe.args(["-hide_banner", "-nostdin", "-filters"]);
    let bytes = checked_output_with_cancel(
        probe,
        "Проверка фильтра colorkey для цветового ключа SDR",
        256 * 1024,
        Duration::from_secs(6),
        Some(cancel),
    )?;
    let text =
        std::str::from_utf8(&bytes).context("Неверный список фильтров цветового ключа SDR")?;
    ensure!(
        text.lines()
            .any(|line| line.split_ascii_whitespace().nth(1) == Some("colorkey")),
        "Цветовой ключ SDR требует FFmpeg с фильтром colorkey"
    );
    canceled(cancel)
}

fn canceled(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка цветового ключа SDR отменена"
    );
    Ok(())
}
