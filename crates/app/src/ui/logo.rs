//! The application logo, resampled to exact device pixels (`Pixels::from_rgba`
//! has no mipmaps, so scaling a large image at draw time would alias).

use std::sync::{Mutex, OnceLock, PoisonError};

use rune::{El, Pixels, SurfaceFit, el};

/// 256x256 source image.
const LOGO_PNG: &[u8] = include_bytes!("../../assets/128x128@2x.png");
const SOURCE_PX: u32 = 256;

/// Decorative, non-interactive logo of `size` points on a display at `scale`.
pub fn view(size: f32, scale: f32) -> El {
    el().size(size, size)
        .pixels_fit(&pixels(device_px(size, scale)), SurfaceFit::Fit)
        .a11y_hidden()
}

fn device_px(size: f32, scale: f32) -> u32 {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (size * scale).round().clamp(1.0, SOURCE_PX as f32) as u32
}

fn source() -> Option<&'static (u32, u32, Vec<u8>)> {
    static SOURCE: OnceLock<Option<(u32, u32, Vec<u8>)>> = OnceLock::new();
    SOURCE
        .get_or_init(|| {
            let image = rune::image::png_rgba8(LOGO_PNG).ok()?;
            let (width, height) = image.dimensions();
            Some((width, height, image.into_raw()))
        })
        .as_ref()
}

/// The logo at `px` x `px` device pixels, cached per size. Empty if decoding fails.
fn pixels(px: u32) -> Pixels {
    static CACHE: Mutex<Vec<(u32, Pixels)>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, cached)) = cache.iter().find(|(size, _)| *size == px) {
        return cached.clone();
    }
    let resampled = source().and_then(|(width, height, rgba)| {
        rune::image::downsample_rgba(*width, *height, rgba, px, px).ok()
    });
    let Some(rgba) = resampled else {
        return Pixels::new();
    };
    let pixels = Pixels::from_rgba(px, px, rgba);
    cache.push((px, pixels.clone()));
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_decodes_with_transparent_corner_and_opaque_centre() {
        let (width, height, rgba) = source().expect("logo decodes");
        assert_eq!((*width, *height), (SOURCE_PX, SOURCE_PX));
        let alpha = |x: u32, y: u32| rgba[((y * width + x) * 4 + 3) as usize];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(width / 2, height / 2), 255);
    }

    #[test]
    fn pixels_are_resampled_to_the_requested_size() {
        for px in [20, 64] {
            assert_eq!(pixels(px).size(), (px, px));
        }
    }

    #[test]
    fn odd_scales_are_safe() {
        for scale in [f32::NAN, f32::INFINITY, 0.0, -2.0] {
            assert_eq!(device_px(20.0, scale), 20);
        }
        assert_eq!(device_px(64.0, 100.0), SOURCE_PX);
        assert_eq!(device_px(0.0, 1.0), 1);
        let _ = view(64.0, f32::NAN);
    }
}
