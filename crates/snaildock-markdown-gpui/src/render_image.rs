use std::sync::Arc;

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use snaildock_markdown::RasterData;

/// Convert a headless BGRA8 `RasterData` buffer into a main-thread `gpui::RenderImage`.
pub fn raster_to_render_image(raster: &RasterData) -> Option<Arc<RenderImage>> {
    let expected = (raster.width_px as usize)
        .checked_mul(raster.height_px as usize)?
        .checked_mul(4)?;
    if raster.bgra_pixels.len() != expected || raster.width_px == 0 || raster.height_px == 0 {
        return None;
    }
    let buf = RgbaImage::from_raw(
        raster.width_px,
        raster.height_px,
        (*raster.bgra_pixels).clone(),
    )?;
    let frame = Frame::new(buf);
    Some(Arc::new(RenderImage::new([frame])))
}
