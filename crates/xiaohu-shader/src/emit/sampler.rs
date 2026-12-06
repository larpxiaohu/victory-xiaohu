//! Immediate samplers: the console's four sampler words (the GPU's public
//! `SQ_IMG_SAMP_WORD0-3` layout) as a D3D12 static sampler.
//!
//! Word 0: address modes x, y, z (bits 0-8, 3 each), log2 of the maximum
//! anisotropy (9-11), comparison function (12-14), reduction (29-30: 0
//! filtering, 1 minimum, 2 maximum). Word 1: minimum and maximum LOD
//! (0-11, 12-23, unsigned 4.8). Word 2: LOD bias (0-13, signed 5.8),
//! magnification and minification filters (20-21, 22-23: point, linear,
//! anisotropic point, anisotropic linear), mip filter (26-27: none, point,
//! linear). Word 3: border colour (30-31: transparent black, opaque black,
//! opaque white, custom).
//!
//! Comparison is the sampling instruction's, not the sampler's: the console
//! encodes a comparison function in every sampler (D3D's default, less or
//! equal, when unused).

/// A static sampler in D3D12 terms; the integers are the `D3D12_FILTER`,
/// `D3D12_TEXTURE_ADDRESS_MODE`, `D3D12_COMPARISON_FUNC` and
/// `D3D12_STATIC_BORDER_COLOR` values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticSampler {
    pub filter: u32,
    /// U, V, W.
    pub address: [u32; 3],
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border: u32,
    pub min_lod: f32,
    pub max_lod: f32,
}

// The floats come from fixed-point fields: never NaN.
impl Eq for StaticSampler {}

impl StaticSampler {
    /// Decodes the four sampler words.
    pub fn from_words(w: [u32; 4]) -> Self {
        let bits = |word: u32, at: u32, n: u32| word >> at & ((1 << n) - 1);
        // wrap, mirror, clamp, mirror once; the half-border modes have no
        // D3D form and become their nearest.
        let address = |m: u32| [1, 2, 3, 5, 3, 5, 4, 5][m as usize];
        let (mag, min, mip) = (bits(w[2], 20, 2), bits(w[2], 22, 2), bits(w[2], 26, 2));
        let reduction = match bits(w[0], 29, 2) {
            1 => 2,
            2 => 3,
            _ => 0,
        };
        let filter = if mag >= 2 || min >= 2 {
            (0x54 | u32::from(mip == 2)) | reduction << 7
        } else {
            (min & 1) << 4 | (mag & 1) << 2 | u32::from(mip == 2) | reduction << 7
        };
        let lod = |v: u32| v as f32 / 256.0;
        // Without a mip filter the sampler clamps to its minimum LOD level.
        let min_lod = lod(bits(w[1], 0, 12));
        let (min_lod, max_lod) = if mip == 0 {
            (min_lod, min_lod)
        } else {
            (min_lod, lod(bits(w[1], 12, 12)))
        };
        StaticSampler {
            filter,
            address: [0, 3, 6].map(|at| address(bits(w[0], at, 3))),
            mip_lod_bias: ((bits(w[2], 0, 14) << 18) as i32 >> 18) as f32 / 256.0,
            max_anisotropy: 1 << bits(w[0], 9, 3).min(4),
            comparison: bits(w[0], 12, 3) + 1,
            // shortcut: a custom border colour (type 3, a table entry) becomes
            // transparent black; upgrade when a title uses one.
            border: bits(w[3], 30, 2) % 3,
            min_lod,
            max_lod,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StaticSampler;

    #[test]
    fn mip_none_clamps_to_min_lod_not_zero() {
        // min_lod = 3.5 (3.5 * 256 = 896), max_lod = 12.0 (3072), mip = 0 (none)
        let w = [0, 896 | (3072 << 12), 0, 0];
        let s = StaticSampler::from_words(w);
        assert_eq!(s.min_lod, 3.5);
        assert_eq!(s.max_lod, 3.5);

        // With mip = 1 (point) or mip = 2 (linear), the full [min_lod, max_lod] range holds.
        for mip in [1u32, 2] {
            let s = StaticSampler::from_words([0, 896 | (3072 << 12), mip << 26, 0]);
            assert_eq!(s.min_lod, 3.5);
            assert_eq!(s.max_lod, 12.0);
        }
    }

    #[test]
    fn anisotropic_filter_emits_mip_point_and_mip_linear() {
        // Anisotropic mag=2, mip=0/1 -> D3D12_FILTER_MIN_MAG_ANISOTROPIC_MIP_POINT (0x54)
        for mip in [0u32, 1] {
            let s = StaticSampler::from_words([0, 0, (2 << 20) | (mip << 26), 0]);
            assert_eq!(s.filter, 0x54);
        }
        // Anisotropic min=3, mip=2 -> D3D12_FILTER_ANISOTROPIC (0x55)
        let s = StaticSampler::from_words([0, 0, (3 << 22) | (2 << 26), 0]);
        assert_eq!(s.filter, 0x55);
        // Minimum reduction (bits 29..30 = 1 -> D3D12 reduction 2 << 7 = 0x100)
        let s = StaticSampler::from_words([1 << 29, 0, (2 << 20) | (1 << 26), 0]);
        assert_eq!(s.filter, 0x154);
        // Maximum reduction (bits 29..30 = 2 -> D3D12 reduction 3 << 7 = 0x180)
        let s = StaticSampler::from_words([2 << 29, 0, (2 << 20) | (2 << 26), 0]);
        assert_eq!(s.filter, 0x1D5);
    }
}
