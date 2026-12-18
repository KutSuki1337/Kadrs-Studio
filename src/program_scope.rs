//! Display-only waveform of the stopped Program's composed RGBA8 bytes.
//! This is a weighted RGB code value, not source Y′, physical luminance,
//! an inferred transfer function, or a calibrated output signal.

use anyhow::{ensure, Result};

pub const LEVELS: usize = 256;
pub const MAX_COLUMNS: usize = 160;
pub const MAX_SIDE: u32 = 720;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waveform {
    columns: usize,
    counts: Box<[u32]>,
    peak: u32,
    pixels: u32,
}

impl Waveform {
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// Row-major density: `counts[level * columns + column]`, with
    /// level zero first and no changed orientation or display scaling.
    pub fn counts(&self) -> &[u32] {
        &self.counts
    }

    pub fn peak(&self) -> u32 {
        self.peak
    }

    pub fn pixels(&self) -> u32 {
        self.pixels
    }

    pub fn count_at(&self, column: usize, level: u8) -> Option<u32> {
        (column < self.columns).then(|| self.counts[usize::from(level) * self.columns + column])
    }
}

/// Count every composed opaque pixel once. Each source column x maps to
/// floor(x * columns / width). Input is borrowed, without copying a frame
/// or measuring UI scaling/letterboxing.
pub fn from_rgba(width: u32, height: u32, bytes: &[u8]) -> Result<Waveform> {
    ensure!(
        (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height),
        "Осциллограмма Program принимает размеры от 1×1 до {MAX_SIDE}×{MAX_SIDE}"
    );
    let width = width as usize;
    let height = height as usize;
    let stride = width * 4;
    // All products are bounded by 720² pixels (2,073,600 input bytes).
    // Even a single density counter cannot exceed 720², far below u32::MAX.
    ensure!(
        bytes.len() == stride * height,
        "Размер буфера не соответствует плотному RGBA8 кадру Program"
    );

    let columns = width.min(MAX_COLUMNS);
    let mut counts = vec![0_u32; LEVELS * columns].into_boxed_slice();
    let mut x_bins = [0_u8; MAX_SIDE as usize];
    // Reuse the integer x mapping in every row instead of dividing per pixel.
    for (x, col) in x_bins[..width].iter_mut().enumerate() {
        *col = (x * columns / width) as u8;
    }
    for row in bytes.chunks_exact(stride) {
        for (pixel, &column) in row.chunks_exact(4).zip(&x_bins[..width]) {
            ensure!(
                pixel[3] == 255,
                "Для осциллограммы нужен непрозрачный RGBA8 кадр Program"
            );
            let [r, g, b] = [
                u32::from(pixel[0]),
                u32::from(pixel[1]),
                u32::from(pixel[2]),
            ];
            let level = (2126 * r + 7152 * g + 722 * b + 5000) / 10_000;
            counts[level as usize * columns + usize::from(column)] += 1;
        }
    }
    let peak = counts.iter().copied().max().unwrap_or(0);
    Ok(Waveform {
        columns,
        counts,
        peak,
        pixels: (width * height) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_rgb_codes_include_primaries_mixed_and_half_up() {
        let colors: [[u8; 4]; 10] = [
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [17, 93, 217, 255],
            [255, 128, 0, 255],
            [0, 5, 179, 255],  // 16.4998
            [0, 14, 76, 255],  // 15.5000
            [0, 24, 157, 255], // 28.5002
        ];
        let expected = [0, 255, 54, 182, 18, 86, 146, 16, 16, 29];
        let waveform = from_rgba(10, 1, colors.as_flattened()).unwrap();
        assert_eq!(waveform.columns(), 10);
        assert_eq!(waveform.pixels(), 10);
        assert_eq!(waveform.peak(), 1);
        let mut oracle = vec![0; 10 * LEVELS];
        for (x, level) in expected.into_iter().enumerate() {
            assert_eq!(waveform.count_at(x, level), Some(1));
            oracle[usize::from(level) * 10 + x] = 1;
        }
        assert_eq!(waveform.counts(), oracle);
    }

    #[test]
    fn all_neutral_codes_are_unchanged_without_video_range_mapping() {
        let bytes: Vec<u8> = (0_u8..=255).flat_map(|c| [c, c, c, 255]).collect();
        let all_gray = from_rgba(1, 256, &bytes).unwrap();
        assert_eq!(all_gray.columns(), 1);
        assert_eq!(all_gray.pixels(), 256);
        assert_eq!(all_gray.peak(), 1);
        assert_eq!(all_gray.counts(), &[1; LEVELS]);
        assert_eq!(all_gray.count_at(0, 255), Some(1));
        assert_eq!(all_gray.count_at(1, 0), None);
        assert_eq!(all_gray.count_at(usize::MAX, 255), None);
    }

    #[test]
    fn x_uses_floor_bins_across_rows_including_first_and_last_columns() {
        const WIDTH: usize = 720;
        let mut bytes = [0, 0, 0, 255].repeat(WIDTH * 2);
        // Destination bin boundaries for width 720, 160 bins:
        // bin0=0..5, bin1=5..9, bin2=9..14, bin159=716..720.
        for (x, y, value) in [
            (4, 0, 12),
            (5, 1, 24),
            (8, 0, 24),
            (9, 0, 48),
            (719, 1, 255),
        ] {
            let i = 4 * (x + y * WIDTH);
            bytes[i..i + 4].copy_from_slice(&[value, value, value, 255]);
        }
        let w = from_rgba(WIDTH as u32, 2, &bytes).unwrap();
        assert_eq!(w.columns(), MAX_COLUMNS);
        assert_eq!(w.counts().len(), LEVELS * MAX_COLUMNS);
        assert_eq!(w.count_at(0, 0), Some(9));
        assert_eq!(w.count_at(1, 0), Some(6));
        assert_eq!(w.count_at(2, 0), Some(9));
        assert_eq!(w.count_at(159, 0), Some(7));
        assert_eq!(w.count_at(0, 12), Some(1));
        assert_eq!(w.count_at(1, 24), Some(2));
        assert_eq!(w.count_at(2, 48), Some(1));
        assert_eq!(w.count_at(159, 255), Some(1));
        assert_eq!(w.count_at(0, 24), Some(0));
        assert_eq!(w.count_at(159, 24), Some(0));
        assert_eq!(w.count_at(160, 0), None);
    }

    #[test]
    fn full_cap_counts_every_baked_black_pixel_without_saturation() {
        let image = [0_u8, 0, 0, 255].repeat(MAX_SIDE as usize * MAX_SIDE as usize);
        let w = from_rgba(MAX_SIDE, MAX_SIDE, &image).unwrap();
        assert_eq!(w.pixels(), 518_400);
        assert_eq!(w.peak(), 3_600);
        assert_eq!(w.counts()[..MAX_COLUMNS].iter().sum::<u32>(), w.pixels());
        assert!(w.counts()[MAX_COLUMNS..].iter().all(|&c| c == 0));
        assert_eq!(w.count_at(0, 0), Some(3_600));
        assert_eq!(w.count_at(1, 0), Some(2_880));
    }

    #[test]
    fn malformed_scope_has_no_partial_result() {
        for (w, h, bytes) in [
            (0, 1, &[0, 0, 0, 255][..]),
            (1, 0, &[][..]),
            (721, 1, &[][..]),
            (1, 721, &[][..]),
            (u32::MAX, u32::MAX, &[][..]),
            (1, 1, &[0, 0, 0][..]),
            (1, 1, &[0, 0, 0, 255, 0][..]),
            (1, 1, &[255, 255, 255, 0][..]),
            (2, 1, &[255, 255, 255, 255, 0, 0, 0, 254][..]),
        ] {
            assert!(from_rgba(w, h, bytes).is_err(), "accepted {w}×{h}");
        }
    }
}
