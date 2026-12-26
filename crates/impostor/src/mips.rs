//! Pixel dilation of the transparent texels and the alpha-weighted mip chains (port of `_dilate` and
//! `alpha_weighted_mips` in `impostor.py`).
//!
//! All arithmetic runs in `f64` like the `NumPy` code, and values are truncated to `u8` at the same points, so the
//! levels match the Python output for the same input.

/// The eight neighbour offsets `(dy, dx)` in the order the Python dilation visits them.
const NEIGHBOURS: [(isize, isize); 8] = [
    (-1, -1),
    (-1, 0),
    (-1, 1),
    (0, -1),
    (0, 1),
    (1, -1),
    (1, 0),
    (1, 1),
];

/// One RGBA8 mip level produced by [`alpha_weighted_mips`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Level {
    /// Level width in texels.
    pub width: usize,
    /// Level height in texels.
    pub height: usize,
    /// Row-major RGBA8 bytes.
    pub data: Vec<u8>,
}

/// Fills the transparent texels of the first `channels` channels from their opaque neighbours, in place.
///
/// Each iteration gives every transparent texel that touches an opaque texel the mean of its opaque neighbours
/// (eight-connected, zero-padded at the border), then marks it opaque. Only the masked-out texels change; the mask
/// itself is not modified between calls.
///
/// # Arguments
///
/// * `data` - Pixel bytes, `stride` bytes per pixel, `width * height` pixels; only the first `channels` bytes of
///   every pixel are filled.
/// * `width` - Image width in texels.
/// * `height` - Image height in texels.
/// * `stride` - Bytes per pixel in `data`.
/// * `channels` - Number of leading channels to fill (3 for albedo, 4 for surface).
/// * `mask` - Opaque texels, `width * height` long (`true` is opaque and is never overwritten).
/// * `iterations` - Number of rings to grow.
pub fn dilate(
    data: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    channels: usize,
    mask: &[bool],
    iterations: usize,
) {
    let pixels = width * height;
    let mut work = vec![0.0f64; pixels * channels];
    for pixel in 0..pixels {
        for channel in 0..channels {
            work[pixel * channels + channel] = f64::from(data[pixel * stride + channel]);
        }
    }
    let mut current = mask.to_vec();
    for _ in 0..iterations {
        let mut accumulated = vec![0.0f64; pixels * channels];
        let mut counts = vec![0.0f64; pixels];
        for (dy, dx) in NEIGHBOURS {
            for y in 0..height {
                for x in 0..width {
                    let ny = y as isize + dy;
                    let nx = x as isize + dx;
                    if ny < 0 || nx < 0 || ny >= height as isize || nx >= width as isize {
                        continue;
                    }
                    let neighbour = ny as usize * width + nx as usize;
                    if !current[neighbour] {
                        continue;
                    }
                    let pixel = y * width + x;
                    counts[pixel] += 1.0;
                    for channel in 0..channels {
                        accumulated[pixel * channels + channel] +=
                            work[neighbour * channels + channel];
                    }
                }
            }
        }
        let grow: Vec<bool> = (0..pixels)
            .map(|pixel| !current[pixel] && counts[pixel] > 0.0)
            .collect();
        for pixel in 0..pixels {
            if grow[pixel] {
                for channel in 0..channels {
                    work[pixel * channels + channel] =
                        accumulated[pixel * channels + channel] / counts[pixel];
                }
                current[pixel] = true;
            }
        }
    }
    for pixel in 0..pixels {
        for channel in 0..channels {
            data[pixel * stride + channel] =
                work[pixel * channels + channel].clamp(0.0, 255.0) as u8;
        }
    }
}

/// Sums the four samples of a 2x2 block in the order the Python slices add them:
/// `[0::2, 0::2]`, `[1::2, 0::2]`, `[0::2, 1::2]`, `[1::2, 1::2]`.
///
/// # Arguments
///
/// * `values` - Row-major plane of `width` columns.
/// * `width` - Plane width (the cropped even width).
/// * `out_x` - Output column (the 2x2 block starts at `2 * out_x`).
/// * `out_y` - Output row (the 2x2 block starts at `2 * out_y`).
///
/// # Returns
///
/// The sum of the four samples.
fn block_sum(values: &[f64], width: usize, out_x: usize, out_y: usize) -> f64 {
    let x = 2 * out_x;
    let y = 2 * out_y;
    values[y * width + x]
        + values[(y + 1) * width + x]
        + values[y * width + x + 1]
        + values[(y + 1) * width + x + 1]
}

/// Generates the alpha-weighted albedo and surface mip chains of one layer.
///
/// Albedo is pooled with alpha weights (premultiplied colour, then un-premultiplied, alpha averaged). Surface channels
/// are pooled with the albedo alpha as weight; the normal xy is re-normalised with its z recomputed from the unit
/// disc. Every level is cropped to an even size before pooling. The loop stops when either side reaches 1.
///
/// # Arguments
///
/// * `albedo` - Base RGBA8 pixels, `width * height * 4` bytes.
/// * `surface` - Base card-space surface RGBA8 pixels, `width * height * 4` bytes.
/// * `width` - Base width in texels.
/// * `height` - Base height in texels.
///
/// # Returns
///
/// `(albedo_levels, surface_levels)`, base first, each level stored as RGBA8.
#[must_use]
pub fn alpha_weighted_mips(
    albedo: &[u8],
    surface: &[u8],
    width: usize,
    height: usize,
) -> (Vec<Level>, Vec<Level>) {
    let mut albedo_levels = vec![Level {
        width,
        height,
        data: albedo.to_vec(),
    }];
    let mut surface_levels = vec![Level {
        width,
        height,
        data: surface.to_vec(),
    }];
    let mut current_albedo: Vec<f64> = albedo.iter().map(|&value| f64::from(value)).collect();
    let mut current_surface: Vec<f64> = surface.iter().map(|&value| f64::from(value)).collect();
    let mut cur_width = width;
    let mut cur_height = height;

    while cur_width > 1 && cur_height > 1 {
        let new_height = cur_height / 2 * 2;
        let new_width = cur_width / 2 * 2;
        current_albedo = crop(&current_albedo, cur_width, new_width, new_height);
        current_surface = crop(&current_surface, cur_width, new_width, new_height);
        cur_width = new_width;
        cur_height = new_height;

        let out_width = cur_width / 2;
        let out_height = cur_height / 2;
        let alpha: Vec<f64> = (0..cur_width * cur_height)
            .map(|index| current_albedo[index * 4 + 3] / 255.0)
            .collect();
        let premultiplied: Vec<[f64; 3]> = (0..cur_width * cur_height)
            .map(|index| {
                let a = alpha[index];
                [
                    current_albedo[index * 4] * a,
                    current_albedo[index * 4 + 1] * a,
                    current_albedo[index * 4 + 2] * a,
                ]
            })
            .collect();

        let mut next_albedo = vec![0.0f64; out_width * out_height * 4];
        let mut pooled_channels: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for (channel, pooled_channel) in pooled_channels.iter_mut().enumerate() {
            let plane: Vec<f64> = premultiplied.iter().map(|pixel| pixel[channel]).collect();
            *pooled_channel = (0..out_width * out_height)
                .map(|index| {
                    block_sum(&plane, cur_width, index % out_width, index / out_width) * 0.25
                })
                .collect();
        }
        let pooled_alpha: Vec<f64> = (0..out_width * out_height)
            .map(|index| block_sum(&alpha, cur_width, index % out_width, index / out_width) * 0.25)
            .collect();
        for index in 0..out_width * out_height {
            let alpha_value = pooled_alpha[index];
            let safe_alpha = if alpha_value > 1e-5 { alpha_value } else { 1.0 };
            for channel in 0..3 {
                next_albedo[index * 4 + channel] =
                    (pooled_channels[channel][index] / safe_alpha).clamp(0.0, 255.0);
            }
            next_albedo[index * 4 + 3] = alpha_value * 255.0;
        }

        let normal_x: Vec<f64> = (0..cur_width * cur_height)
            .map(|index| current_surface[index * 4] / 127.5 - 1.0)
            .collect();
        let normal_y: Vec<f64> = (0..cur_width * cur_height)
            .map(|index| current_surface[index * 4 + 1] / 127.5 - 1.0)
            .collect();
        let normal_z: Vec<f64> = (0..cur_width * cur_height)
            .map(|index| {
                (1.0 - normal_x[index] * normal_x[index] - normal_y[index] * normal_y[index])
                    .max(0.0)
                    .sqrt()
            })
            .collect();
        let normal_weight: Vec<f64> = (0..out_width * out_height)
            .map(|index| block_sum(&alpha, cur_width, index % out_width, index / out_width) * 0.25)
            .collect();

        let weighted_average = |values: &[f64]| -> Vec<f64> {
            let weighted: Vec<f64> = values
                .iter()
                .zip(alpha.iter())
                .map(|(value, weight)| value * weight)
                .collect();
            (0..out_width * out_height)
                .map(|index| {
                    let total =
                        block_sum(&weighted, cur_width, index % out_width, index / out_width);
                    let safe_weight = if normal_weight[index] > 1e-5 {
                        normal_weight[index]
                    } else {
                        1.0
                    };
                    total * 0.25 / safe_weight
                })
                .collect()
        };
        let average_x = weighted_average(&normal_x);
        let average_y = weighted_average(&normal_y);
        let average_z = weighted_average(&normal_z);
        let average_b = weighted_average(
            &(0..cur_width * cur_height)
                .map(|index| current_surface[index * 4 + 2])
                .collect::<Vec<_>>(),
        );
        let average_a = weighted_average(
            &(0..cur_width * cur_height)
                .map(|index| current_surface[index * 4 + 3])
                .collect::<Vec<_>>(),
        );

        let mut next_surface = vec![0.0f64; out_width * out_height * 4];
        for index in 0..out_width * out_height {
            let length = (average_x[index] * average_x[index]
                + average_y[index] * average_y[index]
                + average_z[index] * average_z[index])
                .sqrt();
            let length = if length > 1e-6 { length } else { 1.0 };
            next_surface[index * 4] =
                (average_x[index] / length * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0;
            next_surface[index * 4 + 1] =
                (average_y[index] / length * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0;
            next_surface[index * 4 + 2] = average_b[index];
            next_surface[index * 4 + 3] = average_a[index];
        }

        current_albedo = next_albedo;
        current_surface = next_surface;
        cur_width = out_width;
        cur_height = out_height;
        albedo_levels.push(Level {
            width: cur_width,
            height: cur_height,
            data: to_u8(&current_albedo),
        });
        surface_levels.push(Level {
            width: cur_width,
            height: cur_height,
            data: to_u8(&current_surface),
        });
    }
    (albedo_levels, surface_levels)
}

/// Crops a 4-channel float plane to its top-left `new_width` by `new_height` texels.
///
/// # Arguments
///
/// * `values` - Row-major plane of `old_width` texels, 4 channels each.
/// * `old_width` - Current width in texels.
/// * `new_width` - Cropped width in texels (not larger than `old_width`).
/// * `new_height` - Cropped height in texels.
///
/// # Returns
///
/// The cropped plane.
fn crop(values: &[f64], old_width: usize, new_width: usize, new_height: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(new_width * new_height * 4);
    for row in 0..new_height {
        let start = row * old_width * 4;
        out.extend_from_slice(&values[start..start + new_width * 4]);
    }
    out
}

/// Clamps a float plane to `[0, 255]` and truncates it to bytes, as `NumPy`'s `clip(...).astype(uint8)` does.
///
/// # Arguments
///
/// * `values` - The float samples.
///
/// # Returns
///
/// The byte samples.
fn to_u8(values: &[f64]) -> Vec<u8> {
    values
        .iter()
        .map(|value| value.clamp(0.0, 255.0) as u8)
        .collect()
}
