//! Dequantisation matrices (ISO/IEC 18181-1 annex F/C.6): one per kind of
//! transform and channel, either the defaults or coded parametrically.
//!
//! The defaults of the final standard were not available in any public
//! text: they are written from memory and checked against libjxl's output
//! (see `research/images/jxl.md`).

use std::sync::{Arc, OnceLock};

use super::Result;
use super::bits::BitReader;
use crate::ImageError;

fn invalid() -> ImageError {
    ImageError::Invalid("JPEG XL: bad dequantisation matrix")
}

/// Sizes (rows, columns) of the 17 matrices, always wide.
pub(crate) const SIZES: [(usize, usize); 17] = [
    (8, 8),
    (8, 8),
    (8, 8),
    (8, 8),
    (16, 16),
    (32, 32),
    (8, 16),
    (8, 32),
    (16, 32),
    (8, 8),
    (8, 8),
    (64, 64),
    (32, 64),
    (128, 128),
    (64, 128),
    (256, 256),
    (128, 256),
];

#[derive(Clone, Debug)]
enum Encoding {
    Identity([[f32; 3]; 3]),
    Dct2([[f32; 6]; 3]),
    Dct4 { mults: [[f32; 2]; 3], bands: Vec<[f32; 3]> },
    Dct4x8 { mults: [f32; 3], bands: Vec<[f32; 3]> },
    Afv { params: [[f32; 9]; 3], bands4x8: Vec<[f32; 3]>, bands4x4: Vec<[f32; 3]> },
    Dct(Vec<[f32; 3]>),
    Raw { den: f32, values: Vec<Vec<f32>> },
}

fn transpose3<const N: usize>(per_channel: [[f64; N]; 3]) -> Vec<[f32; 3]> {
    (0..N).map(|i| [per_channel[0][i] as f32, per_channel[1][i] as f32, per_channel[2][i] as f32]).collect()
}

const DCT4X8_BANDS: [[f64; 4]; 3] = [
    [2198.050556016380522, -0.96269623020744692, -0.76194253026666783, -0.6551140670773547],
    [764.3655248643528689, -0.92630200888366945, -0.9675229603596517, -0.27845290869168118],
    [527.107573587542228, -1.4594385811273854, -1.450082094097871593, -1.5843722511996204],
];
const DCT4X4_BANDS: [[f64; 4]; 3] = [[2200.0, 0.0, 0.0, 0.0], [392.0, 0.0, 0.0, 0.0], [112.0, -0.25, -0.25, -0.5]];

fn big(scale: f64, base: [f64; 3]) -> Vec<[f32; 3]> {
    transpose3([
        [base[0] * scale, -1.025, -0.78, -0.65012, -0.19041574084286472, -0.20819395464, -0.421064, -0.32733845535848671],
        [
            base[1] * scale,
            -0.3041958212306401,
            -0.3633036457487539,
            -0.35660379990111464,
            -0.3443074455424403,
            -0.33699592683512467,
            -0.30180866526242109,
            -0.27321683125358037,
        ],
        [base[2] * scale, -1.2, -1.2, -0.8, -0.7, -0.7, -0.4, -0.5],
    ])
}

fn default_encoding(i: usize) -> Encoding {
    const SQ: [f64; 3] = [26629.073922049845, 9311.3238710010046, 4992.2486445538634];
    const RECT: [f64; 3] = [23629.073922049845, 8611.3238710010046, 4492.2486445538634];
    match i {
        0 => Encoding::Dct(transpose3([
            [3150.0, 0.0, -0.4, -0.4, -0.4, -2.0],
            [560.0, 0.0, -0.3, -0.3, -0.3, -0.3],
            [512.0, -2.0, -1.0, 0.0, -1.0, -2.0],
        ])),
        1 => Encoding::Identity([[280.0, 3160.0, 3160.0], [60.0, 864.0, 864.0], [18.0, 200.0, 200.0]]),
        2 => Encoding::Dct2([
            [3840.0, 2560.0, 1280.0, 640.0, 480.0, 300.0],
            [960.0, 640.0, 320.0, 180.0, 140.0, 120.0],
            [640.0, 320.0, 128.0, 64.0, 32.0, 16.0],
        ]),
        3 => Encoding::Dct4 { mults: [[1.0, 1.0]; 3], bands: transpose3(DCT4X4_BANDS) },
        4 => Encoding::Dct(transpose3([
            [
                8996.8725711814115328,
                -1.3000777393353804,
                -0.49424529824571225,
                -0.439093774457103443,
                -0.6350101832695744,
                -0.90177264050827612,
                -1.6162099239887414,
            ],
            [
                3191.48366296844234752,
                -0.67424582104194355,
                -0.80745813428471001,
                -0.44925837484843441,
                -0.35865440981033403,
                -0.31322389111877305,
                -0.37615025315725483,
            ],
            [
                1157.50408145487200256,
                -2.0531423165804414,
                -1.4,
                -0.50687130033378396,
                -0.42708730624733904,
                -1.4856834539296244,
                -4.9209142884401604,
            ],
        ])),
        5 => Encoding::Dct(transpose3([
            [15718.40830982518931456, -1.025, -0.98, -0.9012, -0.4, -0.48819395464, -0.421064, -0.27],
            [
                7305.7636810695983104,
                -0.8041958212306401,
                -0.7633036457487539,
                -0.55660379990111464,
                -0.49785304658857626,
                -0.43699592683512467,
                -0.40180866526242109,
                -0.27321683125358037,
            ],
            [
                3803.53173721215041536,
                -3.060733579805728,
                -2.0413270132490346,
                -2.0235650159727417,
                -0.5495389509954993,
                -0.4,
                -0.4,
                -0.3,
            ],
        ])),
        6 => Encoding::Dct(transpose3([
            [7240.7734393502, -0.7, -0.7, -0.2, -0.2, -0.2, -0.5],
            [1448.15468787004, -0.5, -0.5, -0.5, -0.2, -0.2, -0.2],
            [506.854140754517, -1.4, -0.2, -0.5, -0.5, -1.5, -3.6],
        ])),
        7 => Encoding::Dct(transpose3([
            [16283.2494710648897, -1.7812845336559429, -1.6309059012653515, -1.0382179034313539, -0.85, -0.7, -0.9, -1.2360638576849587],
            [5089.15750884921511936, -0.320049391452786891, -0.35362849922161446, -0.30340000000000003, -0.61, -0.5, -0.5, -0.6],
            [3397.77603275308720128, -0.321327362693153371, -0.34507619223117997, -0.70340000000000003, -0.9, -1.0, -1.0, -1.1754605576265209],
        ])),
        8 => Encoding::Dct(transpose3([
            [13844.97076442300573, -0.97113799999999995, -0.658, -0.42026, -0.22712, -0.2206, -0.226, -0.6],
            [
                4798.964084220744293,
                -0.61125308982767057,
                -0.83770786552491361,
                -0.79014862079498627,
                -0.2692727459704829,
                -0.38272769465388551,
                -0.22924222653091453,
                -0.20719098826199578,
            ],
            [1807.236946760964614, -1.2, -1.2, -0.7, -0.7, -0.7, -0.4, -0.5],
        ])),
        9 => Encoding::Dct4x8 { mults: [1.0; 3], bands: transpose3(DCT4X8_BANDS) },
        10 => Encoding::Afv {
            params: [
                [3072.0, 3072.0, 256.0, 256.0, 256.0, 414.0, 0.0, 0.0, 0.0],
                [1024.0, 1024.0, 50.0, 50.0, 50.0, 58.0, 0.0, 0.0, 0.0],
                [384.0, 384.0, 12.0, 12.0, 12.0, 22.0, -0.25, -0.25, -0.25],
            ],
            bands4x8: transpose3(DCT4X8_BANDS),
            bands4x4: transpose3(DCT4X4_BANDS),
        },
        11 => Encoding::Dct(big(0.9, SQ)),
        12 => Encoding::Dct(big(0.65, RECT)),
        13 => Encoding::Dct(big(1.8, SQ)),
        14 => Encoding::Dct(big(1.3, RECT)),
        15 => Encoding::Dct(big(3.6, SQ)),
        _ => Encoding::Dct(big(2.6, RECT)),
    }
}

fn mult(v: f32) -> f32 {
    if v > 0.0 { 1.0 + v } else { 1.0 / (1.0 - v) }
}

fn band_values(params: &[[f32; 3]], c: usize) -> Result<Vec<f32>> {
    let mut out = Vec::with_capacity(params.len());
    let mut v = params[0][c];
    out.push(v);
    for p in &params[1..] {
        v *= mult(p[c]);
        out.push(v);
    }
    if out.iter().any(|&b| b.is_nan() || b <= 0.0 || !b.is_finite()) {
        return Err(invalid());
    }
    Ok(out)
}

fn interpolate(pos: f32, max: f32, bands: &[f32]) -> f32 {
    let len = bands.len();
    if len == 1 {
        return bands[0];
    }
    let scaled = pos * (len - 1) as f32 / max;
    let idx = (scaled.floor() as usize).min(len - 2);
    let frac = scaled - idx as f32;
    let (a, b) = (bands[idx], bands[idx + 1]);
    a * (b / a).powf(frac)
}

/// Weights for a `rows` x `cols` matrix from distance bands.
fn dct_weights(params: &[[f32; 3]], c: usize, rows: usize, cols: usize) -> Result<Vec<f32>> {
    let b = band_values(params, c)?;
    let mut out = vec![0f32; rows * cols];
    for y in 0..rows {
        let dy = y as f32 / (rows - 1).max(1) as f32;
        for x in 0..cols {
            let dx = x as f32 / (cols - 1).max(1) as f32;
            let d = (dx * dx + dy * dy).sqrt();
            out[y * cols + x] = interpolate(d, std::f32::consts::SQRT_2 + 1e-6, &b);
        }
    }
    Ok(out)
}

fn weights(e: &Encoding, c: usize, rows: usize, cols: usize) -> Result<Vec<f32>> {
    let small = rows == 8 && cols == 8;
    match e {
        Encoding::Dct(b) => dct_weights(b, c, rows, cols),
        Encoding::Identity(p) if small => {
            let mut w = vec![p[c][0]; 64];
            w[1] = p[c][1];
            w[8] = p[c][1];
            w[9] = p[c][2];
            Ok(w)
        }
        Encoding::Dct2(p) if small => {
            let mut w = vec![0f32; 64];
            let p = &p[c];
            w[1] = p[0];
            w[8] = p[0];
            w[9] = p[1];
            for y in 0..2 {
                for x in 0..2 {
                    w[y * 8 + x + 2] = p[2];
                    w[(y + 2) * 8 + x] = p[2];
                    w[(y + 2) * 8 + x + 2] = p[3];
                }
            }
            for y in 0..4 {
                for x in 0..4 {
                    w[y * 8 + x + 4] = p[4];
                    w[(y + 4) * 8 + x] = p[4];
                    w[(y + 4) * 8 + x + 4] = p[5];
                }
            }
            w[0] = 1.0;
            Ok(w)
        }
        Encoding::Dct4 { mults, bands } if small => {
            let w4 = dct_weights(bands, c, 4, 4)?;
            let mut w = vec![0f32; 64];
            for y in 0..8 {
                for x in 0..8 {
                    w[y * 8 + x] = w4[(y / 2) * 4 + x / 2];
                }
            }
            w[1] /= mults[c][0];
            w[8] /= mults[c][0];
            w[9] /= mults[c][1];
            Ok(w)
        }
        Encoding::Dct4x8 { mults, bands } if small => {
            let w48 = dct_weights(bands, c, 4, 8)?;
            let mut w = vec![0f32; 64];
            for y in 0..8 {
                for x in 0..8 {
                    w[y * 8 + x] = w48[(y / 2) * 8 + x];
                }
            }
            w[8] /= mults[c];
            Ok(w)
        }
        Encoding::Afv { params, bands4x8, bands4x4 } if small => {
            const FREQS: [f32; 16] = [
                0.0,
                0.0,
                0.8517778890324296,
                5.37778436506804,
                0.0,
                0.0,
                4.734747904497923,
                5.449245381693219,
                1.6598270267479331,
                4.0,
                7.275749096817861,
                10.423227632456525,
                2.662932286148962,
                7.630657783650829,
                8.962388608184032,
                12.97166202570235,
            ];
            let p = &params[c];
            let w48 = dct_weights(bands4x8, c, 4, 8)?;
            let w44 = dct_weights(bands4x4, c, 4, 4)?;
            let lo = 0.8517778890324296f32;
            let hi = 12.97166202570235f32 - lo + 1e-6;
            let mut b = [p[5]; 4];
            for i in 1..4 {
                b[i] = b[i - 1] * mult(p[5 + i]);
            }
            if b.iter().any(|&v| v.is_nan() || v <= 0.0) {
                return Err(invalid());
            }
            let mut w = vec![0f32; 64];
            w[0] = 1.0;
            w[1] = p[0];
            w[8] = p[1];
            w[2] = p[2];
            w[16] = p[3];
            w[18] = p[4];
            for y in 0..4 {
                for x in 0..4 {
                    if x < 2 && y < 2 {
                        continue;
                    }
                    w[2 * y * 8 + 2 * x] = interpolate(FREQS[y * 4 + x] - lo, hi, &b);
                }
            }
            for y in 0..4 {
                for x in 0..8 {
                    if x == 0 && y == 0 {
                        continue;
                    }
                    w[(2 * y + 1) * 8 + x] = w48[y * 8 + x];
                }
            }
            for y in 0..4 {
                for x in 0..4 {
                    if x == 0 && y == 0 {
                        continue;
                    }
                    w[2 * y * 8 + 2 * x + 1] = w44[y * 4 + x];
                }
            }
            Ok(w)
        }
        Encoding::Raw { den, values } => {
            let v = values.get(c).ok_or_else(invalid)?;
            if v.len() != rows * cols {
                return Err(invalid());
            }
            Ok(v.iter().map(|&q| 1.0 / (q * den)).collect())
        }
        _ => Err(invalid()),
    }
}

/// The inverse weights (multipliers) of every matrix and channel.
/// Entries that use the default encoding are stored as `None` and resolved
/// lazily on first access via [`Self::table`] so small images never build the
/// unused 64x64..256x256 default tables.
pub(crate) struct Matrices {
    /// `m[table]`, `Some(custom)` or `None` for the process-cached default.
    m: Vec<Option<Table>>,
}

impl Matrices {
    /// Inverse weights of table `i`, resolving the default table lazily.
    #[inline]
    pub(crate) fn table(&self, i: usize) -> &Table {
        if let Some(custom) = &self.m[i] {
            custom
        } else {
            default_table_ref(i)
        }
    }
}

/// Inverse weights of one table from its encoding.
fn inverse(e: &Encoding, i: usize) -> Result<[Vec<f32>; 3]> {
    let (rows, cols) = SIZES[i];
    let mut per = [Vec::new(), Vec::new(), Vec::new()];
    for (c, slot) in per.iter_mut().enumerate() {
        let w = weights(e, c, rows, cols)?;
        *slot = w.iter().map(|&v| if v > 0.0 && v.is_finite() { 1.0 / v } else { f32::NAN }).collect();
        if slot.iter().skip(1).any(|v| !v.is_finite()) {
            return Err(invalid());
        }
    }
    Ok(per)
}

/// The default tables, computed once per process (the large ones take a
/// while).
type Table = Arc<[Vec<f32>; 3]>;

fn default_table_ref(i: usize) -> &'static Table {
    static T: [OnceLock<Table>; 17] = [const { OnceLock::new() }; 17];
    T[i].get_or_init(|| {
        Arc::new(inverse(&default_encoding(i), i).expect("built-in JXL default quant matrix is valid"))
    })
}

fn read_bands(br: &mut BitReader) -> Result<Vec<[f32; 3]>> {
    let n = br.read(4) as usize + 1;
    let mut out = vec![[0f32; 3]; n];
    for c in 0..3 {
        for (i, b) in out.iter_mut().enumerate() {
            b[c] = br.f16()? * if i == 0 { 64.0 } else { 1.0 };
        }
    }
    Ok(out)
}

impl Matrices {
    /// Read the matrices (the HF global section). `raw` decodes a modular
    /// image of the given size for the RAW encoding of table `i`.
    pub(crate) fn read(
        br: &mut BitReader,
        mut raw: impl FnMut(&mut BitReader, usize, usize, usize) -> Result<Vec<Vec<i32>>>,
    ) -> Result<Matrices> {
        let mut encodings: Vec<Option<Encoding>> = Vec::with_capacity(17);
        if br.bit() {
            encodings.extend((0..17).map(|_| None));
        } else {
            for (i, &(rows, cols)) in SIZES.iter().enumerate() {
                let small = rows == 8 && cols == 8;
                let mode = br.read(3);
                let e = match mode {
                    0 => {
                        encodings.push(None);
                        continue;
                    }
                    1 if small => {
                        let mut p = [[0f32; 3]; 3];
                        for row in p.iter_mut() {
                            for v in row.iter_mut() {
                                *v = br.f16()? * 64.0;
                            }
                        }
                        Encoding::Identity(p)
                    }
                    2 if small => {
                        let mut p = [[0f32; 6]; 3];
                        for row in p.iter_mut() {
                            for v in row.iter_mut() {
                                *v = br.f16()? * 64.0;
                            }
                        }
                        Encoding::Dct2(p)
                    }
                    3 if small => {
                        let mut mults = [[0f32; 2]; 3];
                        for row in mults.iter_mut() {
                            for v in row.iter_mut() {
                                *v = br.f16()?;
                            }
                        }
                        Encoding::Dct4 { mults, bands: read_bands(br)? }
                    }
                    4 if small => {
                        let mut mults = [0f32; 3];
                        for v in mults.iter_mut() {
                            *v = br.f16()?;
                        }
                        Encoding::Dct4x8 { mults, bands: read_bands(br)? }
                    }
                    5 if small => {
                        let mut params = [[0f32; 9]; 3];
                        for row in params.iter_mut() {
                            for (k, v) in row.iter_mut().enumerate() {
                                *v = br.f16()? * if k < 6 { 64.0 } else { 1.0 };
                            }
                        }
                        let bands4x8 = read_bands(br)?;
                        let bands4x4 = read_bands(br)?;
                        Encoding::Afv { params, bands4x8, bands4x4 }
                    }
                    6 => Encoding::Dct(read_bands(br)?),
                    7 => {
                        let den = br.f16()?;
                        let values = raw(br, i, rows, cols)?;
                        Encoding::Raw { den, values: values.into_iter().map(|c| c.into_iter().map(|v| v as f32).collect()).collect() }
                    }
                    _ => return Err(invalid()),
                };
                br.check()?;
                encodings.push(Some(e));
            }
        }
        let mut m = Vec::with_capacity(17);
        for (i, e) in encodings.iter().enumerate() {
            m.push(match e {
                None => None,
                Some(e) => Some(Arc::new(inverse(e, i)?)),
            });
        }
        Ok(Matrices { m })
    }
}
