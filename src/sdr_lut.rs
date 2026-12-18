//! A bounded subset of the Adobe 3D .cube grammar and an RGB8 code-space
//! trilinear sampler. The data neither names a file nor runs a command.
//! Source signal admission and Y'CbCr conversion belong to the compositor.

use anyhow::{bail, ensure, Context, Result};
use same_file::Handle;
use serde::{
    de::{self, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::Read,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SIZE: u8 = 33;
const MIN_SIZE: u8 = 2;
const MAX_NODES: usize = 33 * 33 * 33;
const MAX_LINE_BYTES: usize = 1024;
const MAX_TITLE_BYTES: usize = 128;
const MAX_NUMBER_BYTES: usize = 64;

type Node = [u16; 3];

/// A path-independent red-fastest lattice, co-owned by history and render
/// recipes. Identity is computed from the immutable data, not deserialized.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CubeLut {
    size: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<Arc<str>>,
    rows: Arc<Vec<Node>>,
    #[serde(skip)]
    identity: bool,
}

impl CubeLut {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_FILE_BYTES,
            "LUT должен занимать от 1 байта до 4 МиБ"
        );
        let text = std::str::from_utf8(bytes).context("LUT должен быть текстом UTF-8")?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut size = None;
        let mut title = None;
        let mut domain_min = false;
        let mut domain_max = false;
        let mut rows = Vec::new();

        for (line_no, raw) in text.split_inclusive('\n').enumerate() {
            let line = if let Some(before_lf) = raw.strip_suffix('\n') {
                before_lf.strip_suffix('\r').unwrap_or(before_lf)
            } else {
                raw
            };
            let parse_line = || -> Result<&str> {
                ensure!(line.len() <= MAX_LINE_BYTES, "слишком длинная строка");
                ensure!(
                    !line
                        .chars()
                        .any(|c| (c.is_control() && c != '\t') || c == '\u{feff}'),
                    "недопустимый управляющий символ"
                );
                Ok(line.trim_matches([' ', '\t']))
            };
            let line = parse_line().with_context(|| format!("Строка LUT {}", line_no + 1))?;
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut word = line.splitn(2, [' ', '\t', '#']);
            let first = word.next().unwrap_or_default();
            let line_result = (|| -> Result<()> {
                match first {
                    "TITLE" => {
                        ensure!(
                            rows.is_empty() && title.is_none(),
                            "повторный или поздний TITLE"
                        );
                        let rest = line[first.len()..].trim_start_matches([' ', '\t']);
                        let (value, rest) = rest
                            .strip_prefix('"')
                            .and_then(|v| v.split_once('"'))
                            .context("TITLE должен быть в двойных кавычках без экранирования")?;
                        let rest = rest.trim_start_matches([' ', '\t']);
                        ensure!(
                            rest.is_empty() || rest.starts_with('#'),
                            "лишние поля TITLE"
                        );
                        validate_title(value)?;
                        title = Some(Arc::from(value));
                    }
                    "LUT_3D_SIZE" => {
                        ensure!(
                            rows.is_empty() && size.is_none(),
                            "повторный или поздний LUT_3D_SIZE"
                        );
                        let rest = before_comment(&line[first.len()..]);
                        let field = rest.trim_matches([' ', '\t']);
                        ensure!(
                            !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()),
                            "LUT_3D_SIZE требует одно целое число"
                        );
                        let n: u8 = field.parse().context("неверный размер LUT")?;
                        rows = Vec::with_capacity(node_count(n)?);
                        size = Some(n);
                    }
                    "DOMAIN_MIN" | "DOMAIN_MAX" => {
                        ensure!(rows.is_empty(), "директива домена после данных LUT");
                        let seen = if first == "DOMAIN_MIN" {
                            &mut domain_min
                        } else {
                            &mut domain_max
                        };
                        ensure!(!*seen, "повторная директива {first}");
                        let expected = if first == "DOMAIN_MIN" {
                            Unit::Zero
                        } else {
                            Unit::One
                        };
                        let values = triple(&line[first.len()..])?;
                        ensure!(
                            values.iter().all(|&v| v == expected),
                            "поддерживается только точный нормализованный домен [0, 1]"
                        );
                        *seen = true;
                    }
                    _ => {
                        // Unknown directives (including 1D/shaper) can never
                        // be parsed as a finite decimal RGB triple.
                        let n =
                            size.context("ожидался LUT_3D_SIZE (1D и shaper не поддерживаются)")?;
                        ensure!(rows.len() < node_count(n)?, "лишние строки таблицы LUT");
                        rows.push(triple(line)?.map(Unit::quantized));
                    }
                }
                Ok(())
            })();
            line_result.with_context(|| format!("Строка LUT {}", line_no + 1))?;
        }
        Self::from_parts(size.context("Нет LUT_3D_SIZE")?, title, rows)
    }

    /// Read a bounded regular local file. Do not follow user-selected
    /// symlink/reparse components or accept a URL / UNC / device path.
    /// This checks stable identity, not the mount's physical transport.
    pub fn read(path: &Path) -> Result<Self> {
        let path = explicit_local_path(path)?;
        let (mut file, before) = open_local(&path)?;
        let num = usize::try_from(before.len()).context("Недопустимый размер LUT")?;
        let handle = Handle::from_file(file.try_clone()?)?;
        let mut bytes = vec![0; num];
        file.read_exact(&mut bytes)
            .context("Не удалось прочитать файл LUT")?;
        ensure!(
            file.read(&mut [0; 1])? == 0,
            "Файл LUT вырос во время чтения"
        );
        let (also, after) = open_local(&path)?;
        ensure!(
            same_snapshot(&before, &file.metadata()?)?
                && same_snapshot(&before, &after)?
                && Handle::from_file(also)? == handle,
            "Файл LUT изменился во время чтения"
        );
        Self::parse(&bytes)
    }

    pub fn size(&self) -> u8 {
        self.size
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Identity on the supported RGB8 signal at every strength.
    pub fn is_identity(&self) -> bool {
        self.identity
    }

    pub fn validate(&self) -> Result<()> {
        validate_parts(self.size, self.title(), self.rows.len())
    }

    fn from_parts(size: u8, title: Option<Arc<str>>, rows: Vec<Node>) -> Result<Self> {
        validate_parts(size, title.as_deref(), rows.len())?;
        let identity = identity_lattice(size, &rows);
        Ok(Self {
            size,
            title,
            rows: Arc::new(rows),
            identity,
        })
    }
}

fn validate_parts(size: u8, title: Option<&str>, count: usize) -> Result<()> {
    let wanted = node_count(size)?;
    ensure!(
        count == wanted,
        "LUT содержит {count} строк вместо {wanted}"
    );
    if let Some(title) = title {
        validate_title(title)?;
    }
    Ok(())
}

fn validate_title(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= MAX_TITLE_BYTES
            && !value
                .chars()
                .any(|c| c.is_control() || matches!(c, '"' | '\u{feff}')),
        "TITLE должен содержать 1–{MAX_TITLE_BYTES} байт без кавычек и управляющих символов"
    );
    Ok(())
}

fn identity_lattice(size: u8, rows: &[Node]) -> bool {
    let n = usize::from(size);
    let den = u32::from(size - 1);
    let at = |axis: usize| ((axis as u32 * 65535 + den / 2) / den) as u16;
    // The exact ideal lattice is affine and trilinear interpolation is a
    // convex combination. With node error <=1.5 u16 ticks including node
    // quantization, the RGB8 error is <=1.5/257, at any allowed strength.
    // It can never cross a half-code rounding boundary.
    rows.iter().enumerate().all(|(i, rgb)| {
        rgb[0].abs_diff(at(i % n)) <= 1
            && rgb[1].abs_diff(at(i / n % n)) <= 1
            && rgb[2].abs_diff(at(i / (n * n))) <= 1
    })
}

fn node_count(size: u8) -> Result<usize> {
    ensure!(
        (MIN_SIZE..=MAX_SIZE).contains(&size),
        "Размер 3D LUT должен быть 2–33"
    );
    Ok(usize::from(size).pow(3))
}

fn before_comment(line: &str) -> &str {
    line.split_once('#').map_or(line, |(head, _)| head)
}

fn triple(line: &str) -> Result<[Unit; 3]> {
    let mut fields = before_comment(line).split_ascii_whitespace();
    let mut value = [Unit::Zero; 3];
    for channel in &mut value {
        *channel = decimal(
            fields
                .next()
                .context("ожидались три числовых значения RGB")?,
        )?;
    }
    ensure!(fields.next().is_none(), "ожидались ровно три числа RGB");
    Ok(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Zero,
    Fraction(u16),
    One,
}
impl Unit {
    fn quantized(self) -> u16 {
        match self {
            Unit::Zero => 0,
            Unit::Fraction(x) => x,
            Unit::One => 65_535,
        }
    }
}

/// Consume a bounded decimal (optional sign, point and decimal exponent).
/// Validate f64 finiteness, but quantize base-10 text directly: fractional
/// numbers rounded by the f64 parser cannot sneak outside [0,1] or flip an
/// exact threshold, e.g. the authored 0.3 belongs to tick 19661.
fn decimal(token: &str) -> Result<Unit> {
    ensure!(
        (1..=MAX_NUMBER_BYTES).contains(&token.len()),
        "неверная длина числа"
    );
    let value: f64 = token
        .parse()
        .context("ожидалось конечное десятичное число")?;
    ensure!(
        value.is_finite() && (0.0..=1.0).contains(&value),
        "значение LUT вне [0, 1]"
    );

    let (mantissa, exponent) = match token.split_once(['e', 'E']) {
        Some((m, e)) => (
            m,
            i64::from(e.parse::<i32>().context("неверный десятичный экспонент")?),
        ),
        None => (token, 0),
    };
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.strip_prefix(['-', '+']).unwrap_or(mantissa);
    let mut digits = [0_u8; MAX_NUMBER_BYTES];
    let mut len = 0;
    let mut frac = 0_i64;
    let mut point = false;
    for byte in mantissa.bytes() {
        if byte == b'.' && !point {
            point = true;
        } else {
            ensure!(byte.is_ascii_digit(), "неверное десятичное число");
            digits[len] = byte - b'0';
            len += 1;
            frac += i64::from(point);
        }
    }
    ensure!(len > 0, "нет цифр в числе LUT");
    let Some(first) = digits[..len].iter().position(|&c| c != 0) else {
        return Ok(Unit::Zero);
    };
    let scale = exponent - frac;
    let position = (len - first) as i64 + scale;
    ensure!(!negative && position <= 1, "значение LUT вне [0, 1]");
    if position == 1 {
        ensure!(
            digits[first] == 1 && digits[first + 1..len].iter().all(|&c| c == 0),
            "значение LUT вне [0, 1]"
        );
        return Ok(Unit::One);
    }
    if position < -5 {
        return Ok(Unit::Fraction(0));
    }

    // Multiply significand by 65535 in little-endian decimal digits,
    // preserving the exact decimal point. The following digit tests >= .5.
    let mut product = [0_u8; MAX_NUMBER_BYTES + 5];
    let mut carry = 0_u32;
    let mut end = 0;
    for &digit in digits[first..len].iter().rev() {
        let x = u32::from(digit) * 65_535 + carry;
        product[end] = (x % 10) as u8;
        end += 1;
        carry = x / 10;
    }
    while carry != 0 {
        product[end] = (carry % 10) as u8;
        end += 1;
        carry /= 10;
    }
    let shift = usize::try_from(-scale).context("ошибка масштаба десятичного числа")?;
    let mut quantized = 0_u32;
    if shift < end {
        for &digit in product[shift..end].iter().rev() {
            quantized = 10 * quantized + u32::from(digit);
        }
    }
    if shift > 0 && product.get(shift - 1).is_some_and(|&x| x >= 5) {
        quantized += 1;
    }
    Ok(Unit::Fraction(u16::try_from(quantized)?))
}

impl<'de> Deserialize<'de> for CubeLut {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            size: u8,
            #[serde(default, deserialize_with = "deserialize_title")]
            title: Option<Arc<str>>,
            #[serde(deserialize_with = "deserialize_rows")]
            rows: Vec<Node>,
        }

        let data = Wire::deserialize(deserializer)?;
        Self::from_parts(data.size, data.title, data.rows).map_err(de::Error::custom)
    }
}

fn deserialize_title<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Arc<str>>, D::Error> {
    struct Title;
    impl Visitor<'_> for Title {
        type Value = Option<Arc<str>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a bounded .cube title string")
        }
        fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
            validate_title(value).map_err(E::custom)?;
            Ok(Some(Arc::from(value)))
        }
    }
    d.deserialize_str(Title)
}

fn deserialize_rows<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<Node>, D::Error> {
    struct Rows;
    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<Node>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("up to 35937 triples of normalized unsigned 16-bit LUT codes")
        }
        fn visit_seq<S: SeqAccess<'de>>(
            self,
            mut seq: S,
        ) -> std::result::Result<Self::Value, S::Error> {
            let hint = seq.size_hint().unwrap_or(0);
            if hint > MAX_NODES {
                return Err(de::Error::custom("Слишком много строк LUT"));
            }
            let mut rows = Vec::with_capacity(hint);
            while let Some(node) = seq.next_element::<Node>()? {
                if rows.len() == MAX_NODES {
                    return Err(de::Error::custom("Слишком много строк LUT"));
                }
                if rows.len() == rows.capacity() {
                    let next = if rows.is_empty() {
                        8
                    } else {
                        (2 * rows.len()).min(MAX_NODES)
                    };
                    rows.reserve_exact(next - rows.len());
                }
                rows.push(node);
            }
            Ok(rows)
        }
    }
    d.deserialize_seq(Rows)
}

fn explicit_local_path(path: &Path) -> Result<PathBuf> {
    let local_syntax = |path: &Path| {
        let text = path.to_string_lossy();
        !text.starts_with("//") && !text.starts_with("\\\\") && !text.contains("://")
    };
    ensure!(
        !path.as_os_str().is_empty() && local_syntax(path),
        "Выберите локальный файл LUT, а не сетевой путь"
    );
    ensure!(
        !path.components().any(|c| c == Component::ParentDir),
        "Путь к LUT не должен содержать .."
    );
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    ensure!(local_syntax(&full), "Выберите локальный файл LUT");
    #[cfg(windows)]
    {
        use std::path::Prefix;
        ensure!(
            matches!(full.components().next(), Some(Component::Prefix(prefix)) if
                matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "LUT требует обычный локальный дисковый путь"
        );
    }
    Ok(full)
}

fn checked_local_metadata(path: &Path) -> Result<Metadata> {
    let mut built = PathBuf::new();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        built.push(part.as_os_str());
        if matches!(part, Component::Prefix(_)) {
            continue;
        }
        let info = fs::symlink_metadata(&built).context("Не удалось открыть локальный LUT")?;
        ensure!(
            !info.is_symlink(),
            "Символьная ссылка в пути LUT не поддерживается"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                info.file_attributes() & 0x400 == 0,
                "Точка повторной обработки в пути LUT не поддерживается"
            );
        }
        if parts.peek().is_some() {
            ensure!(info.is_dir(), "Ожидался обычный каталог LUT");
        } else {
            ensure!(
                info.is_file() && (1..=MAX_FILE_BYTES as u64).contains(&info.len()),
                "Ожидался непустой обычный файл LUT до 4 МиБ"
            );
            return Ok(info);
        }
    }
    bail!("Нет локального файла LUT");
}

fn open_local(path: &Path) -> Result<(File, Metadata)> {
    let before = checked_local_metadata(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW + O_NONBLOCK: refuse a swapped final symlink and avoid
        // blocking if an ordinary file was swapped for a FIFO after stat.
        options.custom_flags(0o400000 | 0o4000);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).context("Не удалось открыть LUT")?;
    ensure!(
        same_snapshot(&before, &file.metadata()?)?,
        "Файл LUT заменён при открытии"
    );
    Ok((file, before))
}

fn same_snapshot(before: &Metadata, after: &Metadata) -> Result<bool> {
    if !after.is_file() || before.len() != after.len() || before.modified()? != after.modified()? {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Clone, Copy)]
struct Axis {
    low: u8,
    high: u8,
    t: u8,
}

/// An RGB24 in-place transform. The Arc is shallow; no frame or lattice
/// copy, no per-pixel allocation, and no fractional intermediate rounding.
pub struct Trilinear {
    rows: Arc<Vec<Node>>,
    side: usize,
    axis: [Axis; 256],
    strength: u64,
    bypass: bool,
}

impl Trilinear {
    pub fn new(lut: &CubeLut, strength: u8) -> Result<Self> {
        lut.validate()?;
        ensure!(strength <= 100, "Интенсивность LUT должна быть 0–100%");
        let side = usize::from(lut.size);
        Ok(Self {
            rows: lut.rows.clone(),
            side,
            axis: std::array::from_fn(|code| {
                let index = code * (side - 1);
                let low = index / 255;
                Axis {
                    low: low as u8,
                    high: (low + 1).min(side - 1) as u8,
                    t: (index % 255) as u8,
                }
            }),
            strength: u64::from(strength),
            bypass: strength == 0 || lut.is_identity(),
        })
    }

    pub fn apply_rgb24(&self, frame: &mut [u8]) -> Result<()> {
        ensure!(frame.len() % 3 == 0, "Неполный RGB24 пиксель для LUT");
        if self.bypass {
            return Ok(());
        }
        const INTERP_DEN: u64 = 255 * 255 * 255;
        // 65535=255*257. Cancel the RGB8 output factor of 255 exactly.
        const SRC_FACTOR: u64 = 257 * INTERP_DEN;
        const FINAL_DEN: u64 = 100 * SRC_FACTOR;
        let side = self.side;
        let page = side * side;
        let input_weight = 100 - self.strength;
        let rows = &self.rows;
        for pixel in frame.chunks_exact_mut(3) {
            let r = self.axis[usize::from(pixel[0])];
            let g = self.axis[usize::from(pixel[1])];
            let b = self.axis[usize::from(pixel[2])];
            let (x0, x1) = (usize::from(r.low), usize::from(r.high));
            let (y0, y1) = (side * usize::from(g.low), side * usize::from(g.high));
            let (z0, z1) = (page * usize::from(b.low), page * usize::from(b.high));
            let corners = [
                rows[z0 + y0 + x0],
                rows[z0 + y0 + x1],
                rows[z0 + y1 + x0],
                rows[z0 + y1 + x1],
                rows[z1 + y0 + x0],
                rows[z1 + y0 + x1],
                rows[z1 + y1 + x0],
                rows[z1 + y1 + x1],
            ];
            let (tx, ty, tz) = (u64::from(r.t), u64::from(g.t), u64::from(b.t));
            let mix = |v0: u64, v1: u64, t| (255 - t) * v0 + t * v1;
            for (c, code) in pixel.iter_mut().enumerate() {
                let x00 = mix(u64::from(corners[0][c]), u64::from(corners[1][c]), tx);
                let x10 = mix(u64::from(corners[2][c]), u64::from(corners[3][c]), tx);
                let x01 = mix(u64::from(corners[4][c]), u64::from(corners[5][c]), tx);
                let x11 = mix(u64::from(corners[6][c]), u64::from(corners[7][c]), tx);
                let rgb_num = mix(mix(x00, x10, ty), mix(x01, x11, ty), tz);
                // Largest numerator is 255*FINAL_DEN (well within u64).
                let num = self.strength * rgb_num + input_weight * u64::from(*code) * SRC_FACTOR;
                *code = ((num + FINAL_DEN / 2) / FINAL_DEN) as u8;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permutation_cube() -> Vec<u8> {
        let mut text = String::from(
            "\u{feff}# Our own test profile\r\nTITLE \"Поворот # test\" # comment\r\n\
             DOMAIN_MIN -0.0 +0e+2 .00\r\nLUT_3D_SIZE 2\r\nDOMAIN_MAX 1.0 10e-1 .1E1\r\n",
        );
        for b in 0..=1 {
            for g in 0..=1 {
                for r in 0..=1 {
                    text.push_str(&format!("{b} {r} {g} # row\r\n"));
                }
            }
        }
        text.into_bytes()
    }

    #[test]
    fn adobe_red_fastest_affine_permutation_and_exact_strength() -> Result<()> {
        let cube = CubeLut::parse(&permutation_cube())?;
        assert_eq!(cube.title(), Some("Поворот # test"));
        assert_eq!(cube.size(), 2);
        assert!(!cube.is_identity());
        let input = [97, 31, 201, 0, 1, 255, 255, 255, 254, 255, 0, 1];
        for strength in [0, 1, 33, 50, 99, 100] {
            let mut got = input;
            let transform = Trilinear::new(&cube, strength)?;
            transform.apply_rgb24(&mut got)?;
            let s = u32::from(strength);
            for (out, old) in got.chunks_exact(3).zip(input.chunks_exact(3)) {
                for (have, src, dst) in [
                    (out[0], old[0], old[2]),
                    (out[1], old[1], old[0]),
                    (out[2], old[2], old[1]),
                ] {
                    let expected = ((100 - s) * u32::from(src) + s * u32::from(dst) + 50) / 100;
                    assert_eq!(u32::from(have), expected);
                }
            }
        }
        assert!(Trilinear::new(&cube, 101).is_err());
        assert!(Trilinear::new(&cube, 0)?.apply_rgb24(&mut [1, 2]).is_err());
        Ok(())
    }

    #[test]
    fn decimal_ticks_preserve_exact_ties_and_irrational_approximation() -> Result<()> {
        for (text, expected) in [
            (".3", 19_661),
            ("0.2999999999999999999", 19_660),
            ("0.3000000000000000001", 19_661),
            ("0.707106781186547524400844362104849039", 46_340),
            ("0.000007", 0),
            ("8E-6", 1),
            ("025E-2", 16_384),
            ("1E-999", 0),
            (".9999999999999999999", 65_535),
        ] {
            assert_eq!(decimal(text)?.quantized(), expected, "{text}");
        }
        assert_ne!(decimal("0.9999999999999999999")?, Unit::One);
        assert_ne!(decimal("+1e-999")?, Unit::Zero);
        for invalid in [
            "-1e-999",
            "1.0000000000000000001",
            "NaN",
            "inf",
            "+1.01",
            "1e",
            "0x1",
        ] {
            assert!(decimal(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn nonseparable_cells_match_independent_tensor_rational_oracle() -> Result<()> {
        let size = 3_u8;
        let n = i64::from(size);
        let rows: Vec<Node> = (0_u32..27)
            .map(|i| {
                [
                    ((i * i * 1731 + 677) % 65_536) as u16,
                    ((i * 10793 + ((i + 11) % 4) * 5093) % 65_536) as u16,
                    ((i * i * i * 809 + 2741) % 65_536) as u16,
                ]
            })
            .collect();
        let cube = CubeLut::from_parts(size, None, rows.clone())?;
        const D: u128 = 255 * 255 * 255;
        let oracle = |rgb: [u8; 3], strength: u8| {
            let mut sum = [0_u128; 3];
            let at = rgb.map(|code| i64::from(code) * (n - 1));
            for z in 0..n {
                for y in 0..n {
                    for x in 0..n {
                        let basis = |node: i64, point: i64| {
                            (255 - (255 * node - point).abs()).max(0) as u128
                        };
                        let w = basis(x, at[0]) * basis(y, at[1]) * basis(z, at[2]);
                        let row = rows[(z * n * n + y * n + x) as usize];
                        for c in 0..3 {
                            sum[c] += w * u128::from(row[c]);
                        }
                    }
                }
            }
            let blend = u128::from(strength);
            let den = 100 * D * 65535;
            std::array::from_fn::<_, 3, _>(|c| {
                let num = blend * sum[c] * 255 + (100 - blend) * D * 65535 * u128::from(rgb[c]);
                ((2 * num + den) / (2 * den)) as u8
            })
        };
        for strength in [0, 1, 19, 50, 77, 100] {
            let kernel = Trilinear::new(&cube, strength)?;
            for r in [0, 1, 59, 127, 128, 199, 254, 255] {
                for g in [0, 71, 127, 128, 204, 255] {
                    for b in [0, 25, 127, 128, 170, 200, 255] {
                        let mut rgb = [r, g, b];
                        kernel.apply_rgb24(&mut rgb)?;
                        assert_eq!(
                            rgb,
                            oracle([r, g, b], strength),
                            "{r}/{g}/{b} strength {strength}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn rounded_identity_nodes_bypass_and_are_bit_equivalent_if_forced_through_math() -> Result<()> {
        let size = 7_u8;
        let nearest = |x| ((x * 65535 + 3) / 6) as u16;
        let mut rows = Vec::new();
        for b in 0..size {
            for g in 0..size {
                for r in 0..size {
                    let [r, g, b] = [r, g, b].map(u32::from);
                    rows.push([
                        nearest(r).saturating_add(1),
                        nearest(g),
                        nearest(b).saturating_sub(1),
                    ]);
                }
            }
        }
        let cube = CubeLut::from_parts(size, None, rows.clone())?;
        assert!(cube.is_identity());
        for strength in [1, 63, 100] {
            let mut trilinear = Trilinear::new(&cube, strength)?;
            assert!(trilinear.bypass);
            trilinear.bypass = false;
            let input: Vec<u8> = (0_u8..=255)
                .flat_map(|r| (0_u8..=255).map(move |g| [r, g, r.wrapping_mul(19) ^ g]))
                .flatten()
                .collect();
            let mut actual = input.clone();
            trilinear.apply_rgb24(&mut actual)?;
            assert_eq!(actual, input);
        }
        rows[0][0] = 2;
        assert!(!CubeLut::from_parts(size, None, rows)?.is_identity());
        Ok(())
    }

    #[test]
    fn rejects_unknown_ambiguous_short_and_out_of_domain_text() -> Result<()> {
        let valid = String::from_utf8(permutation_cube())?;
        let reject = [
            valid.replace("LUT_3D_SIZE 2", "LUT_1D_SIZE 2"),
            valid.replace("LUT_3D_SIZE 2", "LUT_3D_SIZE 34"),
            valid.replace("LUT_3D_SIZE 2", "LUT_3D_SIZE 1"),
            valid.replace("LUT_3D_SIZE 2", "LUT_3D_SIZE 2 3"),
            valid.replace("LUT_3D_SIZE 2", "LUT_3D_SIZE 2\nLUT_3D_SIZE 2"),
            valid.replace("1.0 10e-1 .1E1", "1.0000000000000000001 1 1"),
            valid.replace("1.0 10e-1 .1E1", "0.9999999999999999999 1 1"),
            valid.replace("-0.0 +0e+2 .00", "0.0000000001 0 0"),
            valid.replace("0 0 0 # row", "0 NaN 0 # row"),
            valid.replace("0 0 0 # row", "0 0 0 0 # row"),
            valid.replace("0 0 0 # row", "0\r 0 0 # row"),
            valid.replace("0 0 0 # row", "# row removed"),
            format!("{valid}0 0 0"),
            format!("{valid}DOMAIN_MIN 0 0 0"),
            format!("{valid}#{}", "x".repeat(MAX_LINE_BYTES)),
        ];
        for bad in reject {
            assert!(CubeLut::parse(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(CubeLut::parse(&[0xff, 0xfe, 0x22]).is_err());
        assert!(CubeLut::parse(&vec![0_u8; MAX_FILE_BYTES + 1]).is_err());
        Ok(())
    }

    #[test]
    fn persisted_rows_are_bounded_strict_and_path_independent() -> Result<()> {
        let cube = CubeLut::parse(&permutation_cube())?;
        let wire = serde_json::to_string(&cube)?;
        assert_eq!(serde_json::from_str::<CubeLut>(&wire)?, cube);
        let changed = wire.replace("\"size\":2", "\"size\":2,\"source\":\"file:///x.cube\"");
        assert!(serde_json::from_str::<CubeLut>(&changed).is_err());
        let changed = wire.replace("\"size\":2", "\"size\":2,\"size\":2");
        assert!(serde_json::from_str::<CubeLut>(&changed).is_err());
        for bad in [
            r#"{"size":1,"rows":[[0,0,0]]}"#.into(),
            r#"{"size":2,"rows":[[65536,0,0]]}"#.into(),
            r#"{"size":2,"rows":[[1.0,0,0]]}"#.into(),
            r#"{"size":2,"rows":[[0,0,0,0]]}"#.into(),
            r#"{"size":2,"rows":[[0,0,0]]}"#.into(),
            format!(r#"{{"size":2,"title":null,"rows":[[0,0,0]]}}"#),
            format!(
                r#"{{"size":33,"rows":[{}[0,0,0]]}}"#,
                "[0,0,0],".repeat(MAX_NODES)
            ),
        ] {
            assert!(serde_json::from_str::<CubeLut>(&bad).is_err());
        }
        let good = format!(
            r#"{{"size":33,"rows":[{}[0,0,0]]}}"#,
            "[0,0,0],".repeat(MAX_NODES - 1)
        );
        let largest = serde_json::from_str::<CubeLut>(&good)?;
        assert_eq!(largest.rows.len(), MAX_NODES);
        assert!(Arc::ptr_eq(&largest.clone().rows, &largest.rows));
        Ok(())
    }

    #[test]
    fn read_follows_neither_file_nor_parent_symlink_and_caps_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ordinary = dir.path().join("original.cube");
        fs::write(&ordinary, permutation_cube())?;
        assert_eq!(
            CubeLut::read(&ordinary)?,
            CubeLut::parse(&permutation_cube())?
        );
        assert!(CubeLut::read(Path::new("https://unopened/example.cube")).is_err());
        assert!(CubeLut::read(dir.path()).is_err());
        let big = dir.path().join("big.cube");
        File::create(&big)?.set_len(MAX_FILE_BYTES as u64 + 1)?;
        assert!(CubeLut::read(&big).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let file_link = dir.path().join("link.cube");
            symlink(&ordinary, &file_link)?;
            assert!(CubeLut::read(&file_link).is_err());
            let sub = dir.path().join("actual");
            fs::create_dir(&sub)?;
            fs::copy(&ordinary, sub.join("sub.cube"))?;
            let dir_link = dir.path().join("alias");
            symlink(&sub, &dir_link)?;
            assert!(CubeLut::read(&dir_link.join("sub.cube")).is_err());
        }
        Ok(())
    }
}
