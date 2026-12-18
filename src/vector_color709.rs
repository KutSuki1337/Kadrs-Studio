//! Egress recipes for the lossless RGB Vector Motion Blur spool.
//!
//! The explicitly tagged route requires a proof of same-sized SDR BT.709
//! limited video. Nothing here changes the legacy RGB input to the motion
//! estimator or the format or bytes of its FFV1 spool.

pub(crate) const LEGACY_BAKED_PICTURE: &str = "[0:v:0]format=yuv420p";

/// Convert the full-range RGB codes to limited-range YCbCr with the BT.709
/// matrix, then describe that actual signal. Tagging a default YUV conversion
/// alone would leave the wrong sample values.
pub(crate) const BT709_BAKED_PICTURE: &str = concat!(
    "[0:v:0]scale=iw:ih:flags=bilinear+accurate_rnd:",
    "in_range=pc:out_color_matrix=bt709:out_range=tv,",
    "format=yuv420p,",
    "setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709",
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_retains_the_original_recipe() {
        assert_eq!(LEGACY_BAKED_PICTURE, "[0:v:0]format=yuv420p");
    }

    #[test]
    fn proven_rgb_is_converted_before_tagging_without_changing_geometry() {
        let mut filters = BT709_BAKED_PICTURE
            .strip_prefix("[0:v:0]")
            .unwrap()
            .split(',');
        assert_eq!(
            filters.next(),
            Some(concat!(
                "scale=iw:ih:flags=bilinear+accurate_rnd:",
                "in_range=pc:out_color_matrix=bt709:out_range=tv"
            ))
        );
        assert_eq!(filters.next(), Some("format=yuv420p"));
        assert_eq!(
            filters.next(),
            Some("setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709")
        );
        assert_eq!(filters.next(), None);
    }
}
