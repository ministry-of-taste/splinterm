//! Low-level deterministic CPU raster and alpha-composition primitives.

use swash::scale::image::Content;

use crate::{box_drawing, geometry::Rect};

use super::CachedGlyph;

pub(crate) fn fill_rect(
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    rect: (i32, i32, u32, u32),
    color: [u8; 4],
) {
    let (x, y, width, height) = rect;
    let left = i64::from(x).clamp(0, i64::from(canvas_width));
    let top = i64::from(y).clamp(0, i64::from(canvas_height));
    let right = (i64::from(x) + i64::from(width)).clamp(0, i64::from(canvas_width));
    let bottom = (i64::from(y) + i64::from(height)).clamp(0, i64::from(canvas_height));
    if left >= right || top >= bottom {
        return;
    }
    let stride = usize::try_from(canvas_width).expect("canvas width fits usize") * 4;
    let left = usize::try_from(left).expect("clipped rectangle left fits usize") * 4;
    let right = usize::try_from(right).expect("clipped rectangle right fits usize") * 4;
    let top = usize::try_from(top).expect("clipped rectangle top fits usize");
    let bottom = usize::try_from(bottom).expect("clipped rectangle bottom fits usize");
    let first_start = top * stride + left;
    let first_end = top * stride + right;
    let bgra = [color[2], color[1], color[0], color[3]];
    canvas[first_start..first_start + 4].copy_from_slice(&bgra);
    let mut filled = 4;
    while first_start + filled < first_end {
        let copied = filled.min(first_end - first_start - filled);
        canvas.copy_within(first_start..first_start + copied, first_start + filled);
        filled += copied;
    }
    for row in top + 1..bottom {
        let target = row * stride + left;
        canvas.copy_within(first_start..first_end, target);
    }
}

#[inline]
fn clamp_u8(value: u32) -> u8 {
    u8::try_from(value).unwrap_or(u8::MAX)
}

#[inline]
fn blend_straight_bgra(dst: &mut [u8; 4], fg_b: u8, fg_g: u8, fg_r: u8, alpha_u8: u8) {
    if alpha_u8 == 0 {
        return;
    }
    if alpha_u8 == u8::MAX {
        *dst = [fg_b, fg_g, fg_r, u8::MAX];
        return;
    }
    let alpha = u32::from(alpha_u8);
    let inverse = 255 - alpha;
    dst[0] = clamp_u8(
        pixman_multiply_unorm8(fg_b, alpha).saturating_add(pixman_multiply_unorm8(dst[0], inverse)),
    );
    dst[1] = clamp_u8(
        pixman_multiply_unorm8(fg_g, alpha).saturating_add(pixman_multiply_unorm8(dst[1], inverse)),
    );
    dst[2] = clamp_u8(
        pixman_multiply_unorm8(fg_r, alpha).saturating_add(pixman_multiply_unorm8(dst[2], inverse)),
    );
    dst[3] = clamp_u8(alpha.saturating_add(pixman_multiply_unorm8(dst[3], inverse)));
}

#[inline]
fn blend_premultiplied_rgba_onto_bgra(dst: &mut [u8; 4], src_rgba: [u8; 4]) {
    if src_rgba == [0, 0, 0, 0] {
        return;
    }
    if src_rgba[3] == u8::MAX {
        *dst = [src_rgba[2], src_rgba[1], src_rgba[0], u8::MAX];
        return;
    }
    let inverse = 255 - u32::from(src_rgba[3]);
    dst[0] =
        clamp_u8(u32::from(src_rgba[2]).saturating_add(pixman_multiply_unorm8(dst[0], inverse)));
    dst[1] =
        clamp_u8(u32::from(src_rgba[1]).saturating_add(pixman_multiply_unorm8(dst[1], inverse)));
    dst[2] =
        clamp_u8(u32::from(src_rgba[0]).saturating_add(pixman_multiply_unorm8(dst[2], inverse)));
    dst[3] =
        clamp_u8(u32::from(src_rgba[3]).saturating_add(pixman_multiply_unorm8(dst[3], inverse)));
}

pub(super) fn blend_rect(
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    rect: (i32, i32, u32, u32),
    color: [u8; 4],
) {
    if color[3] == 0 {
        return;
    }
    if color[3] == u8::MAX {
        fill_rect(canvas, canvas_width, canvas_height, rect, color);
        return;
    }
    let (x, y, width, height) = rect;
    let left = i64::from(x).clamp(0, i64::from(canvas_width));
    let top = i64::from(y).clamp(0, i64::from(canvas_height));
    let right = (i64::from(x) + i64::from(width)).clamp(0, i64::from(canvas_width));
    let bottom = (i64::from(y) + i64::from(height)).clamp(0, i64::from(canvas_height));
    if left >= right || top >= bottom {
        return;
    }
    let stride = usize::try_from(canvas_width).expect("canvas width fits usize") * 4;
    let left_bytes = usize::try_from(left).expect("clipped rectangle left fits usize") * 4;
    let right_bytes = usize::try_from(right).expect("clipped rectangle right fits usize") * 4;
    let top_row = usize::try_from(top).expect("clipped rectangle top fits usize");
    let bottom_row = usize::try_from(bottom).expect("clipped rectangle bottom fits usize");
    let alpha = u32::from(color[3]);
    let inverse = 255 - alpha;
    let src_b = pixman_multiply_unorm8(color[2], alpha);
    let src_g = pixman_multiply_unorm8(color[1], alpha);
    let src_r = pixman_multiply_unorm8(color[0], alpha);
    for row in top_row..bottom_row {
        let row_start = row * stride + left_bytes;
        let row_end = row * stride + right_bytes;
        let (pixels, _) = canvas[row_start..row_end].as_chunks_mut::<4>();
        for dst in pixels {
            dst[0] = clamp_u8(src_b.saturating_add(pixman_multiply_unorm8(dst[0], inverse)));
            dst[1] = clamp_u8(src_g.saturating_add(pixman_multiply_unorm8(dst[1], inverse)));
            dst[2] = clamp_u8(src_r.saturating_add(pixman_multiply_unorm8(dst[2], inverse)));
            dst[3] = clamp_u8(alpha.saturating_add(pixman_multiply_unorm8(dst[3], inverse)));
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "glyph blending keeps pre-clipped bounds and hoisted content-specialized hot loops together"
)]
pub(super) fn blend_glyph(
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    x: i32,
    y: i32,
    glyph: &CachedGlyph,
    foreground: [u8; 3],
    clip: Option<(i32, i32, i32, i32)>,
) {
    let glyph_width = usize::try_from(glyph.width).expect("glyph width fits usize");
    let glyph_height = usize::try_from(glyph.height).expect("glyph height fits usize");
    let pixel_count = glyph_width.saturating_mul(glyph_height);
    let bytes_per_pixel = match glyph.content {
        Content::Mask => 1,
        Content::SubpixelMask | Content::Color => 4,
    };
    assert_eq!(
        glyph.data.len(),
        pixel_count.saturating_mul(bytes_per_pixel),
        "Swash glyph image has the expected byte count"
    );
    if glyph.width == 0 || glyph.height == 0 || canvas_width == 0 || canvas_height == 0 {
        return;
    }

    let mut clip_left = 0_i64;
    let mut clip_top = 0_i64;
    let mut clip_right = i64::from(canvas_width);
    let mut clip_bottom = i64::from(canvas_height);
    if let Some((left, top, right, bottom)) = clip {
        clip_left = clip_left.max(i64::from(left));
        clip_top = clip_top.max(i64::from(top));
        clip_right = clip_right.min(i64::from(right));
        clip_bottom = clip_bottom.min(i64::from(bottom));
    }

    let dest_left = i64::from(x).max(clip_left);
    let dest_top = i64::from(y).max(clip_top);
    let dest_right = (i64::from(x) + i64::from(glyph.width)).min(clip_right);
    let dest_bottom = (i64::from(y) + i64::from(glyph.height)).min(clip_bottom);
    if dest_left >= dest_right || dest_top >= dest_bottom {
        return;
    }

    let src_left = usize::try_from(dest_left - i64::from(x)).expect("source x fits usize");
    let src_top = usize::try_from(dest_top - i64::from(y)).expect("source y fits usize");
    let copy_width = usize::try_from(dest_right - dest_left).expect("copy width fits usize");
    let copy_height = usize::try_from(dest_bottom - dest_top).expect("copy height fits usize");
    let canvas_left_bytes = usize::try_from(dest_left).expect("destination x fits usize") * 4;
    let canvas_top = usize::try_from(dest_top).expect("destination y fits usize");
    let canvas_stride = usize::try_from(canvas_width).expect("canvas width fits usize") * 4;
    let copy_width_bytes = copy_width * 4;

    match glyph.content {
        Content::Mask => {
            let fg_r = foreground[0];
            let fg_g = foreground[1];
            let fg_b = foreground[2];
            let fg_bgra = [fg_b, fg_g, fg_r, u8::MAX];
            for row in 0..copy_height {
                let src_start = (src_top + row) * glyph_width + src_left;
                let src_row = &glyph.data[src_start..src_start + copy_width];
                let dst_start = (canvas_top + row) * canvas_stride + canvas_left_bytes;
                let (dst_pixels, _) =
                    canvas[dst_start..dst_start + copy_width_bytes].as_chunks_mut::<4>();
                for (dst, &alpha_u8) in dst_pixels.iter_mut().zip(src_row) {
                    if alpha_u8 == 0 {
                        continue;
                    }
                    if alpha_u8 == u8::MAX {
                        *dst = fg_bgra;
                        continue;
                    }
                    blend_straight_bgra(dst, fg_b, fg_g, fg_r, alpha_u8);
                }
            }
        }
        Content::Color => {
            let src_stride = glyph_width * 4;
            let src_left_bytes = src_left * 4;
            for row in 0..copy_height {
                let src_start = (src_top + row) * src_stride + src_left_bytes;
                let (src_pixels, _) =
                    glyph.data[src_start..src_start + copy_width_bytes].as_chunks::<4>();
                let dst_start = (canvas_top + row) * canvas_stride + canvas_left_bytes;
                let (dst_pixels, _) =
                    canvas[dst_start..dst_start + copy_width_bytes].as_chunks_mut::<4>();
                for (dst, &src_rgba) in dst_pixels.iter_mut().zip(src_pixels) {
                    blend_premultiplied_rgba_onto_bgra(dst, src_rgba);
                }
            }
        }
        Content::SubpixelMask => {
            let fg_r = foreground[0];
            let fg_g = foreground[1];
            let fg_b = foreground[2];
            let fg_bgra = [fg_b, fg_g, fg_r, u8::MAX];
            let src_stride = glyph_width * 4;
            let src_left_bytes = src_left * 4;
            for row in 0..copy_height {
                let src_start = (src_top + row) * src_stride + src_left_bytes;
                let (src_pixels, _) =
                    glyph.data[src_start..src_start + copy_width_bytes].as_chunks::<4>();
                let dst_start = (canvas_top + row) * canvas_stride + canvas_left_bytes;
                let (dst_pixels, _) =
                    canvas[dst_start..dst_start + copy_width_bytes].as_chunks_mut::<4>();
                for (dst, &channels) in dst_pixels.iter_mut().zip(src_pixels) {
                    let alpha_u8 = channels[0]
                        .max(channels[1])
                        .max(channels[2])
                        .max(channels[3]);
                    if alpha_u8 == 0 {
                        continue;
                    }
                    if alpha_u8 == u8::MAX {
                        *dst = fg_bgra;
                        continue;
                    }
                    blend_straight_bgra(dst, fg_b, fg_g, fg_r, alpha_u8);
                }
            }
        }
    }
}

pub(super) fn pixel_index(width: u32, height: u32, x: i32, y: i32) -> Option<usize> {
    let x = u32::try_from(x).ok()?;
    let y = u32::try_from(y).ok()?;
    if x >= width || y >= height {
        return None;
    }
    usize::try_from(y.checked_mul(width)?.checked_add(x)?)
        .ok()?
        .checked_mul(4)
}

fn pixman_multiply_unorm8(value: u8, alpha: u32) -> u32 {
    let product = u32::from(value) * alpha + 0x80;
    ((product >> 8) + product) >> 8
}

pub(super) fn alpha_u8(alpha: u16) -> u8 {
    u8::try_from(u32::from(alpha) * 255 / u32::from(u16::MAX)).expect("16-bit alpha maps to u8")
}

pub(super) fn premultiplied_rgba(rgb: [u8; 3], alpha: u8) -> [u8; 4] {
    [
        u8::try_from(pixman_multiply_unorm8(rgb[0], u32::from(alpha))).unwrap(),
        u8::try_from(pixman_multiply_unorm8(rgb[1], u32::from(alpha))).unwrap(),
        u8::try_from(pixman_multiply_unorm8(rgb[2], u32::from(alpha))).unwrap(),
        alpha,
    ]
}

pub(crate) fn background_bgra(rgb: [u8; 3], alpha: u16) -> [u8; 4] {
    let rgba = premultiplied_rgba(rgb, alpha_u8(alpha));
    [rgba[2], rgba[1], rgba[0], rgba[3]]
}

pub(super) fn blend_premultiplied_pixel(
    canvas: &mut [u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    rgba: [u8; 4],
) {
    let Some(index) = pixel_index(width, height, x, y) else {
        return;
    };
    let inverse = 255 - u32::from(rgba[3]);
    for (destination_channel, source_channel) in canvas[index..index + 3]
        .iter_mut()
        .zip([rgba[2], rgba[1], rgba[0]])
    {
        *destination_channel = u8::try_from(
            u32::from(source_channel)
                .saturating_add(pixman_multiply_unorm8(*destination_channel, inverse))
                .min(255),
        )
        .expect("premultiplied channel fits u8");
    }
    canvas[index + 3] = u8::try_from(
        u32::from(rgba[3])
            .saturating_add(pixman_multiply_unorm8(canvas[index + 3], inverse))
            .min(255),
    )
    .expect("composited alpha fits u8");
}

pub(super) fn blend_pixel(
    canvas: &mut [u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    rgba: [u8; 4],
) {
    let Some(index) = pixel_index(width, height, x, y) else {
        return;
    };
    let alpha = u32::from(rgba[3]);
    let inverse = 255 - alpha;
    for (destination_channel, source_channel) in canvas[index..index + 3]
        .iter_mut()
        .zip([rgba[2], rgba[1], rgba[0]])
    {
        *destination_channel = u8::try_from(
            pixman_multiply_unorm8(source_channel, alpha)
                .saturating_add(pixman_multiply_unorm8(*destination_channel, inverse))
                .min(255),
        )
        .expect("blended channel fits u8");
    }
    canvas[index + 3] = u8::try_from(
        alpha
            .saturating_add(pixman_multiply_unorm8(canvas[index + 3], inverse))
            .min(255),
    )
    .expect("composited alpha fits u8");
}

#[allow(
    clippy::too_many_arguments,
    reason = "canvas bounds, glyph cell, clip, color, and scale are independent raster inputs"
)]
pub(crate) fn paint_box_drawing_cell(
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    character: char,
    cell: Rect,
    clip: Rect,
    color: u32,
    scale_120: u16,
) {
    const I32_EXCLUSIVE_LIMIT: u64 = 0x8000_0000;
    let thickness = box_drawing::default_thickness(cell.width, cell.height, scale_120);
    let Some(mask) = box_drawing::generate(character, cell.width, cell.height, thickness) else {
        return;
    };
    if mask.width == 0 || mask.height == 0 || canvas_width == 0 || canvas_height == 0 {
        return;
    }
    let clip_left = u64::from(clip.x);
    let clip_top = u64::from(clip.y);
    let clip_right = u64::from(clip.x.saturating_add(clip.width)).min(u64::from(canvas_width));
    let clip_bottom = u64::from(clip.y.saturating_add(clip.height)).min(u64::from(canvas_height));
    let cell_right = u64::from(cell.x)
        .saturating_add(u64::from(mask.width))
        .min(I32_EXCLUSIVE_LIMIT);
    let cell_bottom = u64::from(cell.y)
        .saturating_add(u64::from(mask.height))
        .min(I32_EXCLUSIVE_LIMIT);
    let dest_left = u64::from(cell.x).max(clip_left);
    let dest_top = u64::from(cell.y).max(clip_top);
    let dest_right = cell_right.min(clip_right);
    let dest_bottom = cell_bottom.min(clip_bottom);
    if dest_left >= dest_right || dest_top >= dest_bottom {
        return;
    }
    let red = u8::try_from((color >> 16) & 0xff).expect("red channel fits");
    let green = u8::try_from((color >> 8) & 0xff).expect("green channel fits");
    let blue = u8::try_from(color & 0xff).expect("blue channel fits");
    let fg_bgra = [blue, green, red, u8::MAX];
    let mask_width = usize::try_from(mask.width).expect("box mask width fits usize");
    let src_left = usize::try_from(dest_left - u64::from(cell.x)).expect("box src x fits usize");
    let src_top = usize::try_from(dest_top - u64::from(cell.y)).expect("box src y fits usize");
    let copy_width = usize::try_from(dest_right - dest_left).expect("box width fits usize");
    let copy_height = usize::try_from(dest_bottom - dest_top).expect("box height fits usize");
    let canvas_left_bytes = usize::try_from(dest_left).expect("box dst x fits usize") * 4;
    let canvas_top = usize::try_from(dest_top).expect("box dst y fits usize");
    let canvas_stride = usize::try_from(canvas_width).expect("canvas width fits usize") * 4;
    let copy_width_bytes = copy_width * 4;
    for row in 0..copy_height {
        let src_start = (src_top + row) * mask_width + src_left;
        let src_row = &mask.data[src_start..src_start + copy_width];
        let dst_start = (canvas_top + row) * canvas_stride + canvas_left_bytes;
        let (dst_pixels, _) = canvas[dst_start..dst_start + copy_width_bytes].as_chunks_mut::<4>();
        for (dst, &coverage) in dst_pixels.iter_mut().zip(src_row) {
            if coverage == 0 {
                continue;
            }
            if coverage == u8::MAX {
                *dst = fg_bgra;
                continue;
            }
            blend_straight_bgra(dst, blue, green, red, coverage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn reference_blend_glyph(
        canvas: &mut [u8],
        canvas_width: u32,
        canvas_height: u32,
        x: i32,
        y: i32,
        glyph: &CachedGlyph,
        foreground: [u8; 3],
        clip: Option<(i32, i32, i32, i32)>,
    ) {
        for gy in 0..glyph.height {
            for gx in 0..glyph.width {
                let pixel_index = usize::try_from(gy.saturating_mul(glyph.width) + gx).unwrap();
                let source = match glyph.content {
                    Content::Mask => [
                        foreground[0],
                        foreground[1],
                        foreground[2],
                        glyph.data[pixel_index],
                    ],
                    Content::Color => {
                        let offset = pixel_index * 4;
                        [
                            glyph.data[offset],
                            glyph.data[offset + 1],
                            glyph.data[offset + 2],
                            glyph.data[offset + 3],
                        ]
                    }
                    Content::SubpixelMask => {
                        let offset = pixel_index * 4;
                        let alpha = glyph.data[offset..offset + 4]
                            .iter()
                            .copied()
                            .max()
                            .unwrap_or(0);
                        [foreground[0], foreground[1], foreground[2], alpha]
                    }
                };
                let target_x = x + i32::try_from(gx).unwrap();
                let target_y = y + i32::try_from(gy).unwrap();
                if clip.is_some_and(|(left, top, right, bottom)| {
                    target_x < left || target_x >= right || target_y < top || target_y >= bottom
                }) {
                    continue;
                }
                if glyph.content == Content::Color {
                    blend_premultiplied_pixel(
                        canvas,
                        canvas_width,
                        canvas_height,
                        target_x,
                        target_y,
                        source,
                    );
                } else {
                    blend_pixel(
                        canvas,
                        canvas_width,
                        canvas_height,
                        target_x,
                        target_y,
                        source,
                    );
                }
            }
        }
    }

    #[test]
    fn glyph_clip_preserves_inside_overhang_and_rejects_outside_pixels() {
        let glyph = CachedGlyph {
            content: Content::Mask,
            left: 0,
            top: 0,
            width: 2,
            height: 1,
            data: vec![255, 255],
        };
        let mut canvas = vec![0; 2 * 4];
        blend_glyph(
            &mut canvas,
            2,
            1,
            0,
            0,
            &glyph,
            [255, 255, 255],
            Some((0, 0, 1, 1)),
        );
        assert_eq!(&canvas[..4], &[255, 255, 255, 255]);
        assert_eq!(&canvas[4..], &[0, 0, 0, 0]);
    }

    #[test]
    fn premultiplied_color_over_does_not_multiply_source_twice() {
        let mut canvas = vec![10, 20, 30, 255];
        blend_premultiplied_pixel(&mut canvas, 1, 1, 0, 0, [40, 20, 10, 128]);
        assert_eq!(canvas, [15, 30, 55, 255]);
    }

    #[test]
    fn fast_blend_glyph_is_bit_exact_for_all_alphas_contents_and_clips() {
        let width = 16_u32;
        let height = 16_u32;
        let base_canvas: Vec<u8> = (0..usize::try_from(width * height * 4).unwrap())
            .map(|i| u8::try_from((i * 37 + 13) % 256).unwrap())
            .collect();

        // Full 0..=255 alpha sweep for Content::Mask
        let mask_glyph = CachedGlyph {
            content: Content::Mask,
            left: 0,
            top: 0,
            width: 16,
            height: 16,
            data: (0..=255_u8).collect(),
        };
        // Full Content::Color sweep including alpha == 0 with zero AND non-zero RGB, and alpha == 255
        let mut color_data = Vec::with_capacity(16 * 16 * 4);
        for alpha in 0..=255_u8 {
            if alpha == 0 {
                color_data.extend_from_slice(&[12, 34, 56, 0]);
            } else {
                color_data.extend_from_slice(&[
                    alpha / 2,
                    alpha / 3,
                    alpha.saturating_sub(10),
                    alpha,
                ]);
            }
        }
        // Put an exact [0, 0, 0, 0] pixel as well.
        color_data[4..8].copy_from_slice(&[0, 0, 0, 0]);
        let color_glyph = CachedGlyph {
            content: Content::Color,
            left: 0,
            top: 0,
            width: 16,
            height: 16,
            data: color_data,
        };
        // Full Content::SubpixelMask sweep
        let mut subpixel_data = Vec::with_capacity(16 * 16 * 4);
        for i in 0..=255_u8 {
            subpixel_data.extend_from_slice(&[i, i.wrapping_mul(3), i / 2, 0]);
        }
        let subpixel_glyph = CachedGlyph {
            content: Content::SubpixelMask,
            left: 0,
            top: 0,
            width: 16,
            height: 16,
            data: subpixel_data,
        };

        let placements = [
            (0, 0, None),
            (-5, -3, None),
            (10, 12, None),
            (-20, 0, None),
            (2, 3, Some((4, 5, 13, 14))),
            (-4, -4, Some((0, 0, 8, 8))),
            (0, 0, Some((10, 10, 5, 5))),
        ];
        for glyph in [&mask_glyph, &color_glyph, &subpixel_glyph] {
            for &(x, y, clip) in &placements {
                let mut fast = base_canvas.clone();
                let mut reference = base_canvas.clone();
                blend_glyph(&mut fast, width, height, x, y, glyph, [213, 147, 79], clip);
                reference_blend_glyph(
                    &mut reference,
                    width,
                    height,
                    x,
                    y,
                    glyph,
                    [213, 147, 79],
                    clip,
                );
                assert_eq!(
                    fast, reference,
                    "bit-exact mismatch for {:?} at ({x}, {y}) clip={clip:?}",
                    glyph.content
                );
            }
        }
    }

    #[test]
    fn fast_blend_rect_is_bit_exact_with_per_pixel_blend() {
        let width = 12_u32;
        let height = 10_u32;
        let base_canvas: Vec<u8> = (0..usize::try_from(width * height * 4).unwrap())
            .map(|i| u8::try_from((i * 53 + 7) % 256).unwrap())
            .collect();
        for color in [
            [10, 20, 30, 0],
            [10, 20, 30, 1],
            [123, 45, 200, 128],
            [240, 180, 90, 254],
            [240, 180, 90, 255],
        ] {
            for rect in [
                (-2, -1, 8, 6),
                (0, 0, 12, 10),
                (9, 7, 10, 10),
                (20, 0, 4, 4),
            ] {
                let mut fast = base_canvas.clone();
                let mut reference = base_canvas.clone();
                blend_rect(&mut fast, width, height, rect, color);
                for dy in 0..rect.3 {
                    for dx in 0..rect.2 {
                        blend_pixel(
                            &mut reference,
                            width,
                            height,
                            rect.0 + i32::try_from(dx).unwrap(),
                            rect.1 + i32::try_from(dy).unwrap(),
                            color,
                        );
                    }
                }
                assert_eq!(
                    fast, reference,
                    "blend_rect mismatch for {color:?} {rect:?}"
                );
            }
        }
    }
}
