//! HD terrain bake: the 1024 x 1024 map of one ADT, blended from its `_tex0.adt` layers and shaded from its root `.adt`.
//!
//! Each of the 256 chunks is a 64 x 64 block of the map. Its layers are blended bottom-up with their alpha maps, then
//! multiplied by the directional factor from `MCNR` and the tint from `MCCV`. When the layers or the shading cannot be
//! read, the map falls back to the minimap texture upscaled to 1024 px. Holes, the minimum altitude and the dark `MCCV`
//! rims are then masked out, and the four 512 px quadrants are cut out with their edge colours bled into the
//! transparent pixels, ready for WebP.
//!
//! The module performs no I/O and no logging. The caller fills a [`TextureCache`] with the raw BLP bytes it read, and
//! reads the [`HdNotice`] values of a composed ADT to log the fallbacks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use image::imageops::{FilterType, resize};
use image::{DynamicImage, RgbImage, RgbaImage};
use wowread::WowReadError;
use wowread::adt::{
    CHUNK_COUNT, CHUNK_PX, CHUNKS_PER_SIDE, HD_ADT_SIZE, parse_root_heights, parse_root_holes,
    parse_root_shading, parse_tex0_adt,
};

/// Side of the ADT map in pixels: 1024.
const MAP_PX: usize = HD_ADT_SIZE;
/// Side of the ADT map in pixels as `u32`.
const MAP_PX_U32: u32 = 1024;
/// Side of one quadrant of the ADT map in pixels: 512, the zoom-8 tile size.
const QUADRANT_PX: usize = MAP_PX / 2;
/// Side of one quadrant of the ADT map in pixels as `u32`.
const QUADRANT_PX_U32: u32 = MAP_PX_U32 / 2;
/// Side of one downsampled diffuse texture in pixels: 64, one chunk.
const TEXTURE_SIDE: u32 = 64;
/// Bytes of one cached downsampled texture (RGB, 64 x 64).
const TEXTURE_BYTES: usize = CHUNK_PX * CHUNK_PX * 3;
/// Number of 4-connected bleed iterations applied to each quadrant before WebP encoding.
pub const BLEED_ITERATIONS: usize = 8;
/// Gaussian blur radius of the minimum-altitude mask, in pixels.
const HEIGHT_MASK_BLUR_RADIUS: f32 = 1.0;
/// Number of box passes of the Gaussian approximation, as Pillow's `GaussianBlur` uses.
const GAUSSIAN_PASSES: u16 = 3;
/// Max-RGB level where the void fade starts to make a pixel transparent.
const VOID_BLACK_LOW: f32 = 4.0;
/// Max-RGB level where the void fade leaves a pixel fully opaque.
const VOID_BLACK_HIGH: f32 = 16.0;

const _: () = assert!(MAP_PX_U32 as usize == MAP_PX);
const _: () = assert!(QUADRANT_PX_U32 as usize == QUADRANT_PX);
const _: () = assert!(TEXTURE_SIDE as usize == CHUNK_PX);

/// Clamps an `f32` channel value to `0..=255` and truncates it to a byte.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn clamp_u8(value: f32) -> u8 {
    value.clamp(0.0, 255.0) as u8
}

/// Narrows an `f64` parameter or intermediate value to `f32`.
#[allow(clippy::cast_possible_truncation)]
fn narrow_f32(value: f64) -> f32 {
    value as f32
}

/// A diffuse texture downsampled to one chunk: 64 x 64 RGB, row-major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerrainTexture {
    /// `64 * 64 * 3` bytes, RGB, row-major.
    rgb: Vec<u8>,
}

impl TerrainTexture {
    /// Returns the RGB bytes of the texture, row-major.
    ///
    /// # Returns
    ///
    /// `64 * 64 * 3` bytes.
    #[must_use]
    pub fn rgb(&self) -> &[u8] {
        &self.rgb
    }
}

/// Decodes a BLP diffuse texture and downsamples it to one chunk.
///
/// The alpha channel is discarded, as it carries specular data, and the RGB image is resized to 64 x 64 with a Lanczos3
/// filter.
///
/// # Arguments
///
/// * `blp` - The raw BLP file.
///
/// # Returns
///
/// The 64 x 64 RGB texture.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the BLP cannot be decoded or its size does not match its pixels.
pub fn decode_terrain_texture(blp: &[u8]) -> Result<TerrainTexture, WowReadError> {
    let decoded = wowread::blp::decode_blp(blp)?;
    let rgba = RgbaImage::from_raw(decoded.width, decoded.height, decoded.pixels)
        .ok_or_else(|| WowReadError::Format("decoded BLP does not match its size".to_owned()))?;
    let rgb = DynamicImage::ImageRgba8(rgba).to_rgb8();
    let small = resize(&rgb, TEXTURE_SIDE, TEXTURE_SIDE, FilterType::Lanczos3);
    Ok(TerrainTexture {
        rgb: small.into_raw(),
    })
}

/// What the cache knows about one diffuse `FileDataID`.
#[derive(Debug, Clone)]
pub enum CachedTexture {
    /// The texture was read and decoded.
    Ready(Arc<TerrainTexture>),
    /// The texture is not local or could not be read. Its layers are skipped.
    Unavailable,
    /// The texture was read but could not be decoded. An ADT that uses it falls back to the minimap, with this message.
    Failed(String),
}

/// Decoded diffuse textures of one bake run, bounded by a byte cap.
///
/// The caller loads the textures of each batch of ADTs into the cache, then bakes the batch against it, which is read-only
/// and may run in parallel. [`TextureCache::trim`] drops decoded textures that the next batch does not need when the cap is
/// exceeded. `Unavailable` and `Failed` entries are kept, so a missing texture is looked up only once per run.
#[derive(Debug)]
pub struct TextureCache {
    /// Known `FileDataIDs` and their state.
    entries: HashMap<u32, CachedTexture>,
    /// Bytes held by the `Ready` entries.
    bytes: usize,
    /// Cap on the bytes held by the `Ready` entries.
    max_bytes: usize,
}

impl TextureCache {
    /// Creates an empty cache.
    ///
    /// # Arguments
    ///
    /// * `max_bytes` - Cap on the decoded textures kept between batches.
    ///
    /// # Returns
    ///
    /// The empty cache.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// Tells whether a `FileDataID` already has an entry, of any state.
    ///
    /// # Arguments
    ///
    /// * `fdid` - The `FileDataID`.
    ///
    /// # Returns
    ///
    /// True when the `FileDataID` was loaded or marked unavailable before.
    #[must_use]
    pub fn contains(&self, fdid: u32) -> bool {
        self.entries.contains_key(&fdid)
    }

    /// Returns the state of a `FileDataID`.
    ///
    /// # Arguments
    ///
    /// * `fdid` - The `FileDataID`.
    ///
    /// # Returns
    ///
    /// The entry, or `None` when the `FileDataID` was never loaded.
    #[must_use]
    pub fn get(&self, fdid: u32) -> Option<&CachedTexture> {
        self.entries.get(&fdid)
    }

    /// Returns the bytes held by the decoded textures.
    ///
    /// # Returns
    ///
    /// The total size of the `Ready` entries, in bytes.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Decodes the raw BLP of a `FileDataID` and stores the result. A decode failure is stored, not returned.
    ///
    /// # Arguments
    ///
    /// * `fdid` - The `FileDataID`.
    /// * `blp` - The raw BLP bytes read from the client.
    pub fn insert_blp(&mut self, fdid: u32, blp: &[u8]) {
        match decode_terrain_texture(blp) {
            Ok(texture) => {
                self.bytes += TEXTURE_BYTES;
                self.entries
                    .insert(fdid, CachedTexture::Ready(Arc::new(texture)));
            }
            Err(error) => {
                self.entries
                    .insert(fdid, CachedTexture::Failed(error.to_string()));
            }
        }
    }

    /// Records that a `FileDataID` is not local or could not be read.
    ///
    /// # Arguments
    ///
    /// * `fdid` - The `FileDataID`.
    pub fn mark_unavailable(&mut self, fdid: u32) {
        self.entries.insert(fdid, CachedTexture::Unavailable);
    }

    /// Drops decoded textures until the cap holds, keeping the ones in `keep`.
    ///
    /// Only `Ready` entries are dropped. Dropping one only costs a second decode, and the output is the same.
    ///
    /// # Arguments
    ///
    /// * `keep` - `FileDataIDs` the next batch needs.
    pub fn trim(&mut self, keep: &HashSet<u32>) {
        if self.bytes <= self.max_bytes {
            return;
        }
        let candidates: Vec<u32> = self
            .entries
            .iter()
            .filter(|(fdid, entry)| {
                matches!(entry, CachedTexture::Ready(_)) && !keep.contains(fdid)
            })
            .map(|(fdid, _)| *fdid)
            .collect();
        for fdid in candidates {
            if self.bytes <= self.max_bytes {
                break;
            }
            self.entries.remove(&fdid);
            self.bytes = self.bytes.saturating_sub(TEXTURE_BYTES);
        }
    }
}

/// The result of baking the HD map of one ADT, before the masks.
#[derive(Debug, Clone)]
pub struct HdBake {
    /// The 1024 x 1024 RGB map.
    pub image: RgbImage,
    /// The 1024 x 1024 Rec.709 luminance of the interpolated `MCCV` colour, row-major (`1.0` where `MCCV` is absent).
    pub mccv_luminance: Vec<f32>,
}

/// Blends one ADT's layers and applies its shading to a 1024 x 1024 RGB map.
///
/// Each chunk starts from its base layer. Every later layer is blended as `accum * (1 - a) + tile * a`, where `a` is its
/// alpha map divided by 255. A layer whose texture is absent or unavailable is skipped. The blended chunk is multiplied
/// by the directional factor and the tint, then truncated to bytes after clamping to `0..=255`.
///
/// # Arguments
///
/// * `tex0` - The raw bytes of the `_tex0.adt` file.
/// * `root` - The raw bytes of the root `.adt` file.
/// * `cache` - The decoded textures of the run.
///
/// # Returns
///
/// The RGB map and the `MCCV` luminance map.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when either file is malformed, or when a layer uses a texture whose decode failed.
pub fn bake_hd_adt(tex0: &[u8], root: &[u8], cache: &TextureCache) -> Result<HdBake, WowReadError> {
    let tex = parse_tex0_adt(tex0)?;
    let shadings = parse_root_shading(root)?;

    let mut canvas = vec![0u8; MAP_PX * MAP_PX * 3];
    let mut luminance = vec![1f32; MAP_PX * MAP_PX];
    for (chunk_index, shading) in shadings.iter().enumerate().take(CHUNK_COUNT) {
        let mut accum = vec![0f32; CHUNK_PX * CHUNK_PX * 3];
        for (layer_index, layer) in tex.chunks[chunk_index].iter().enumerate() {
            let fdid = usize::try_from(layer.texture_index)
                .ok()
                .and_then(|index| tex.mdid.get(index))
                .copied()
                .unwrap_or(0);
            if fdid == 0 {
                continue;
            }
            let texture = match cache.get(fdid) {
                None | Some(CachedTexture::Unavailable) => continue,
                Some(CachedTexture::Failed(message)) => {
                    return Err(WowReadError::Format(message.clone()));
                }
                Some(CachedTexture::Ready(texture)) => texture,
            };
            let tile = texture.rgb();
            if layer_index == 0 {
                for (target, source) in accum.iter_mut().zip(tile) {
                    *target = f32::from(*source);
                }
            } else {
                for (pixel, alpha_at) in
                    (0..CHUNK_PX * CHUNK_PX).zip(alpha_values(layer.alpha.as_deref()))
                {
                    for channel in 0..3 {
                        let index = pixel * 3 + channel;
                        let tile_value = f32::from(tile[index]);
                        accum[index] = accum[index] * (1.0_f32 - alpha_at) + tile_value * alpha_at;
                    }
                }
            }
        }

        let chunk_y = chunk_index / CHUNKS_PER_SIDE;
        let chunk_x = chunk_index % CHUNKS_PER_SIDE;
        for py in 0..CHUNK_PX {
            for px in 0..CHUNK_PX {
                let pixel = py * CHUNK_PX + px;
                let vertex_colour = shading.vertex_color[pixel];
                let directional = shading.directional[pixel];
                let global = (chunk_y * CHUNK_PX + py) * MAP_PX + chunk_x * CHUNK_PX + px;
                for channel in 0..3 {
                    let lit = accum[pixel * 3 + channel] * directional * vertex_colour[channel];
                    canvas[global * 3 + channel] = clamp_u8(lit);
                }
                luminance[global] = 0.2126_f32 * vertex_colour[0]
                    + 0.7152_f32 * vertex_colour[1]
                    + 0.0722_f32 * vertex_colour[2];
            }
        }
    }

    let image = RgbImage::from_raw(MAP_PX_U32, MAP_PX_U32, canvas)
        .ok_or_else(|| WowReadError::Format("baked canvas does not match its size".to_owned()))?;
    Ok(HdBake {
        image,
        mccv_luminance: luminance,
    })
}

/// Yields the blend weight of each pixel of a layer: its alpha map divided by 255, or `1.0` for the base layer.
///
/// # Arguments
///
/// * `alpha` - The raw alpha map, or `None` for a layer without one.
///
/// # Returns
///
/// `4096` weights in row-major order.
fn alpha_values(alpha: Option<&[u8]>) -> Vec<f32> {
    match alpha {
        Some(raw) => raw
            .iter()
            .map(|value| f32::from(*value) / 255.0_f32)
            .collect(),
        None => vec![1.0_f32; CHUNK_PX * CHUNK_PX],
    }
}

/// Decodes a minimap BLP and brings it to the 1024 x 1024 RGB map of an ADT.
///
/// The alpha channel is discarded. The image is resized with a Lanczos3 filter when it is not already 1024 px.
///
/// # Arguments
///
/// * `blp` - The raw BLP of the minimap texture.
///
/// # Returns
///
/// The 1024 x 1024 RGB map.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the BLP cannot be decoded.
pub fn minimap_to_map(blp: &[u8]) -> Result<RgbImage, WowReadError> {
    let decoded = wowread::blp::decode_blp(blp)?;
    let rgba =
        RgbaImage::from_raw(decoded.width, decoded.height, decoded.pixels).ok_or_else(|| {
            WowReadError::Format("decoded minimap does not match its size".to_owned())
        })?;
    let rgb = DynamicImage::ImageRgba8(rgba).to_rgb8();
    if rgb.width() as usize == MAP_PX && rgb.height() as usize == MAP_PX {
        return Ok(rgb);
    }
    Ok(resize(&rgb, MAP_PX_U32, MAP_PX_U32, FilterType::Lanczos3))
}

/// A notice raised while composing an ADT, for the caller to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HdNotice {
    /// The HD bake failed and the minimap was used instead, with the reason.
    BakeFallback(String),
    /// The hole mask could not be read and was skipped, with the reason.
    HolesMaskSkipped(String),
    /// The minimum-altitude mask could not be read and was skipped, with the reason.
    HeightMaskSkipped(String),
}

/// The inputs of one ADT composition.
#[derive(Debug, Clone, Copy)]
pub struct AdtInputs<'a> {
    /// The `_tex0.adt` bytes, or `None` when the file is absent or unreadable.
    pub tex0: Option<&'a [u8]>,
    /// The root `.adt` bytes, or `None` when the file is absent or unreadable.
    pub root: Option<&'a [u8]>,
    /// The decoded textures of the run.
    pub cache: &'a TextureCache,
    /// The minimap BLP, or `None` when it could not be read.
    pub fallback_minimap: Option<&'a [u8]>,
    /// Minimum terrain altitude in yards; pixels below it are masked out. `None` disables the mask.
    pub min_terrain_z: Option<f64>,
    /// `(low, high)` luminance range of the dark `MCCV` rim fade. `None` disables the fade.
    pub mccv_void_fade: Option<(f64, f64)>,
    /// The `128 x 128` `MH2O` liquid cells of the ADT, or `None` when the ADT has no liquid data.
    pub liquid_cells: Option<&'a [u16]>,
    /// The `128 x 128` liquid depths (`0..=255`), or `None` when absent.
    pub liquid_depths: Option<&'a [u8]>,
}

/// The four quadrants of one composed ADT, ready for WebP, and the notices raised on the way.
#[derive(Debug, Clone)]
pub struct ComposedAdt {
    /// The quadrants `(0,0)`, `(1,0)`, `(0,1)`, `(1,1)`, each 512 x 512 RGBA with its edge colours bled.
    pub quadrants: [RgbaImage; 4],
    /// The fallbacks and skipped masks, in the order they happened.
    pub notices: Vec<HdNotice>,
}

/// Composes the four quadrants of one ADT: the HD bake or the minimap fallback, then water transparency, then the
/// masks, then the cut and bleed.
///
/// The HD bake runs only when both `tex0` and `root` are present. When it fails, or when either file is missing, the
/// minimap is used. Water transparency is applied when `liquid_cells` is present (with optional `liquid_depths`). The
/// holes mask needs the root file, and the altitude mask needs the root file and `min_terrain_z`. The `MCCV` fade needs
/// a successful HD bake and `mccv_void_fade`. The black void fade always runs.
///
/// # Arguments
///
/// * `inputs` - The inputs of this ADT.
///
/// # Returns
///
/// The four quadrants and the notices.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when neither the HD bake nor the minimap can be produced, or when the liquid buffers
/// do not match the expected dimensions.
pub fn compose_adt(inputs: &AdtInputs<'_>) -> Result<ComposedAdt, WowReadError> {
    let mut notices = Vec::new();
    let mut hd: Option<HdBake> = None;
    if let (Some(tex0), Some(root)) = (inputs.tex0, inputs.root) {
        match bake_hd_adt(tex0, root, inputs.cache) {
            Ok(baked) => hd = Some(baked),
            Err(error) => notices.push(HdNotice::BakeFallback(error.to_string())),
        }
    }

    let (map, mccv_luminance) = if let Some(baked) = hd {
        (baked.image, Some(baked.mccv_luminance))
    } else {
        let minimap = inputs.fallback_minimap.ok_or_else(|| {
            WowReadError::Format(
                "HD terrain bake unavailable and no fallback minimap BLP provided".to_owned(),
            )
        })?;
        (minimap_to_map(minimap)?, None)
    };

    let mut rgba = rgb_to_rgba(&map);
    if let Some(cells) = inputs.liquid_cells {
        crate::liquid::apply_water_transparency(&mut rgba, MAP_PX_U32, cells, inputs.liquid_depths)
            .map_err(|error| WowReadError::Format(error.to_string()))?;
    }
    if let Some(root) = inputs.root {
        match parse_root_holes(root) {
            Ok(holes) => mask_terrain_holes(&mut rgba, &holes),
            Err(error) => notices.push(HdNotice::HolesMaskSkipped(error.to_string())),
        }
    }
    if let (Some(min_z), Some(root)) = (inputs.min_terrain_z, inputs.root) {
        match parse_root_heights(root) {
            Ok(heights) => mask_below_terrain_z(&mut rgba, &heights, min_z),
            Err(error) => notices.push(HdNotice::HeightMaskSkipped(error.to_string())),
        }
    }
    if let (Some((low, high)), Some(luminance)) = (inputs.mccv_void_fade, mccv_luminance.as_deref())
    {
        fade_void_mccv(&mut rgba, luminance, low, high);
    }
    fade_void_black(&mut rgba);

    let quadrants = [
        quadrant(&rgba, 0, 0)?,
        quadrant(&rgba, 1, 0)?,
        quadrant(&rgba, 0, 1)?,
        quadrant(&rgba, 1, 1)?,
    ];
    Ok(ComposedAdt { quadrants, notices })
}

/// Converts a 1024 x 1024 RGB map to RGBA with full alpha.
///
/// # Arguments
///
/// * `map` - The RGB map.
///
/// # Returns
///
/// The RGBA buffer, row-major, four bytes per pixel.
fn rgb_to_rgba(map: &RgbImage) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(MAP_PX * MAP_PX * 4);
    for pixel in map.as_raw().chunks_exact(3) {
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    rgba
}

/// Cuts one 512 x 512 quadrant out of the 1024 x 1024 RGBA map and bleeds its edge colours.
///
/// # Arguments
///
/// * `rgba` - The 1024 x 1024 RGBA map, row-major.
/// * `dx` - Quadrant column, `0` or `1`.
/// * `dy` - Quadrant row, `0` or `1`.
///
/// # Returns
///
/// The quadrant as an RGBA image.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the cut buffer does not match the quadrant size.
fn quadrant(rgba: &[u8], dx: usize, dy: usize) -> Result<RgbaImage, WowReadError> {
    let row_bytes = QUADRANT_PX * 4;
    let mut tile = Vec::with_capacity(QUADRANT_PX * row_bytes);
    for row in 0..QUADRANT_PX {
        let start = ((dy * QUADRANT_PX + row) * MAP_PX + dx * QUADRANT_PX) * 4;
        tile.extend_from_slice(&rgba[start..start + row_bytes]);
    }
    bleed_edge_rgb(&mut tile, QUADRANT_PX, QUADRANT_PX, BLEED_ITERATIONS);
    RgbaImage::from_raw(QUADRANT_PX_U32, QUADRANT_PX_U32, tile)
        .ok_or_else(|| WowReadError::Format("quadrant buffer does not match its size".to_owned()))
}

/// Clears the alpha of the pixels inside terrain holes.
///
/// Does nothing when the mask has no hole.
///
/// # Arguments
///
/// * `rgba` - The 1024 x 1024 RGBA map, row-major.
/// * `holes` - The 1024 x 1024 hole mask, row-major.
fn mask_terrain_holes(rgba: &mut [u8], holes: &[bool]) {
    if !holes.iter().any(|hole| *hole) {
        return;
    }
    for (index, hole) in holes.iter().enumerate() {
        if *hole {
            rgba[index * 4 + 3] = 0;
        }
    }
}

/// Fades the alpha of the pixels whose height is below `min_z`, with a 1 px Gaussian edge.
///
/// The mask is 0 below `min_z` and 255 elsewhere, blurred with a 1 px Gaussian, and each alpha is multiplied by the blurred
/// mask divided by 255. Does nothing when no height is below `min_z`.
///
/// # Arguments
///
/// * `rgba` - The 1024 x 1024 RGBA map, row-major.
/// * `heights` - The 1024 x 1024 heights in yards, row-major.
/// * `min_z` - The minimum altitude in yards.
fn mask_below_terrain_z(rgba: &mut [u8], heights: &[f32], min_z: f64) {
    let threshold = narrow_f32(min_z);
    let below: Vec<bool> = heights.iter().map(|height| *height < threshold).collect();
    if !below.iter().any(|value| *value) {
        return;
    }
    let keep: Vec<u8> = below
        .iter()
        .map(|value| if *value { 0 } else { 255 })
        .collect();
    let soft = gaussian_blur_l8(
        &keep,
        MAP_PX,
        MAP_PX,
        HEIGHT_MASK_BLUR_RADIUS,
        GAUSSIAN_PASSES,
    );
    for (index, scale_byte) in soft.iter().enumerate() {
        let scale = f32::from(*scale_byte) / 255.0_f32;
        let alpha = f32::from(rgba[index * 4 + 3]) * scale;
        rgba[index * 4 + 3] = clamp_u8(alpha);
    }
}

/// Cubic Hermite smoothstep between two edges, as `np.float32` arithmetic does it.
///
/// # Arguments
///
/// * `edge0` - Lower edge, where the result leaves `0`.
/// * `edge1` - Upper edge, where the result reaches `1`. When `edge1 <= edge0` the result is a step at `edge1`.
/// * `x` - The value to evaluate.
///
/// # Returns
///
/// A value in `0..=1`.
fn smoothstep(edge0: f64, edge1: f64, x: f32) -> f32 {
    let lower = narrow_f32(edge0);
    if edge1 <= edge0 {
        return if x >= narrow_f32(edge1) { 1.0 } else { 0.0 };
    }
    let width = narrow_f32(edge1 - edge0);
    let t = ((x - lower) / width).clamp(0.0, 1.0);
    t * t * (3.0_f32 - 2.0_f32 * t)
}

/// Marks the pixels reachable from `seed` through 4-connected pixels of `allowed`.
///
/// Seed pixels expand into their allowed neighbours even when they are not allowed themselves. The result holds only
/// allowed pixels.
///
/// # Arguments
///
/// * `seed` - The starting pixels, row-major.
/// * `allowed` - The pixels the fill may pass through, row-major.
/// * `width` - Width of the image in pixels.
///
/// # Returns
///
/// The reached allowed pixels, row-major.
fn flood_fill(seed: &[bool], allowed: &[bool], width: usize) -> Vec<bool> {
    if !seed.iter().any(|value| *value) || !allowed.iter().any(|value| *value) {
        return vec![false; allowed.len()];
    }
    let height = allowed.len() / width;
    let mut reached: Vec<bool> = seed.iter().zip(allowed).map(|(s, a)| *s && *a).collect();
    let mut queue: VecDeque<usize> = seed
        .iter()
        .enumerate()
        .filter(|(_, value)| **value)
        .map(|(index, _)| index)
        .collect();
    while let Some(index) = queue.pop_front() {
        let (y, x) = (index / width, index % width);
        let mut neighbours = Vec::with_capacity(4);
        if y > 0 {
            neighbours.push(index - width);
        }
        if y + 1 < height {
            neighbours.push(index + width);
        }
        if x > 0 {
            neighbours.push(index - 1);
        }
        if x + 1 < width {
            neighbours.push(index + 1);
        }
        for neighbour in neighbours {
            if allowed[neighbour] && !reached[neighbour] {
                reached[neighbour] = true;
                queue.push_back(neighbour);
            }
        }
    }
    reached
}

/// Fades the alpha of dark `MCCV` pixels that are connected to transparent void or to the ADT border.
///
/// Pixels with luminance below `high` are allowed. The fill starts from transparent pixels and from the outer border pixels
/// below `high`. Each reached pixel's alpha is multiplied by the smoothstep of its luminance over `low..high`.
///
/// # Arguments
///
/// * `rgba` - The 1024 x 1024 RGBA map, row-major.
/// * `luminance` - The 1024 x 1024 `MCCV` luminance, row-major.
/// * `low` - Luminance where the alpha reaches `0`.
/// * `high` - Luminance where the alpha stays `1`.
fn fade_void_mccv(rgba: &mut [u8], luminance: &[f32], low: f64, high: f64) {
    let width = MAP_PX;
    let height = MAP_PX;
    let threshold = narrow_f32(high);
    let allowed: Vec<bool> = luminance.iter().map(|value| *value < threshold).collect();
    if !allowed.iter().any(|value| *value) {
        return;
    }
    let mut seed: Vec<bool> = (0..width * height)
        .map(|index| rgba[index * 4 + 3] == 0)
        .collect();
    for x in 0..width {
        seed[x] |= allowed[x];
        seed[(height - 1) * width + x] |= allowed[(height - 1) * width + x];
    }
    for y in 0..height {
        seed[y * width] |= allowed[y * width];
        seed[y * width + width - 1] |= allowed[y * width + width - 1];
    }
    let reached = flood_fill(&seed, &allowed, width);
    if !reached.iter().any(|value| *value) {
        return;
    }
    for (index, is_reached) in reached.iter().enumerate() {
        if *is_reached {
            let fade = smoothstep(low, high, luminance[index]);
            let alpha = f32::from(rgba[index * 4 + 3]) * fade;
            rgba[index * 4 + 3] = clamp_u8(alpha);
        }
    }
}

/// Fades the near-black pixels connected to transparent void or to the ADT border.
///
/// The max of the RGB channels decides the fade: pixels at or below 4 seed the fill from the border, pixels below 16 may be
/// reached, and each reached pixel's alpha is multiplied by the smoothstep of its max channel over `4..16`.
///
/// # Arguments
///
/// * `rgba` - The 1024 x 1024 RGBA map, row-major.
fn fade_void_black(rgba: &mut [u8]) {
    let width = MAP_PX;
    let height = MAP_PX;
    let max_rgb: Vec<f32> = (0..width * height)
        .map(|index| {
            f32::from(
                rgba[index * 4]
                    .max(rgba[index * 4 + 1])
                    .max(rgba[index * 4 + 2]),
            )
        })
        .collect();
    let high = VOID_BLACK_HIGH;
    let low = VOID_BLACK_LOW;
    let allowed: Vec<bool> = max_rgb.iter().map(|value| *value < high).collect();
    if !allowed.iter().any(|value| *value) {
        return;
    }
    let mut seed: Vec<bool> = (0..width * height)
        .map(|index| rgba[index * 4 + 3] == 0)
        .collect();
    for x in 0..width {
        seed[x] |= max_rgb[x] <= low;
        seed[(height - 1) * width + x] |= max_rgb[(height - 1) * width + x] <= low;
    }
    for y in 0..height {
        seed[y * width] |= max_rgb[y * width] <= low;
        seed[y * width + width - 1] |= max_rgb[y * width + width - 1] <= low;
    }
    let reached = flood_fill(&seed, &allowed, width);
    if !reached.iter().any(|value| *value) {
        return;
    }
    for (index, is_reached) in reached.iter().enumerate() {
        if *is_reached {
            let fade = smoothstep(
                f64::from(VOID_BLACK_LOW),
                f64::from(VOID_BLACK_HIGH),
                max_rgb[index],
            );
            let alpha = f32::from(rgba[index * 4 + 3]) * fade;
            rgba[index * 4 + 3] = clamp_u8(alpha);
        }
    }
}

/// Fills the RGB of transparent pixels from their opaque neighbours, without changing any alpha.
///
/// Each iteration gives every transparent pixel next to a pixel with alpha above zero the mean RGB of those neighbours (up,
/// down, left, right, summed in that order). Filled pixels count as opaque for the next iteration. This keeps chroma
/// subsampling and mip filtering from pulling black into coastlines. An image that is fully opaque or fully transparent is
/// left as it is.
///
/// # Arguments
///
/// * `rgba` - The RGBA buffer, row-major, four bytes per pixel; the RGB bytes are rewritten in place.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
/// * `iterations` - Number of bleed iterations.
pub fn bleed_edge_rgb(rgba: &mut [u8], width: usize, height: usize, iterations: usize) {
    let count = width * height;
    let mut valid: Vec<bool> = (0..count).map(|index| rgba[index * 4 + 3] > 0).collect();
    if iterations == 0 || valid.iter().all(|value| *value) || !valid.iter().any(|value| *value) {
        return;
    }
    let mut rgb: Vec<[f32; 3]> = (0..count)
        .map(|index| {
            [
                f32::from(rgba[index * 4]),
                f32::from(rgba[index * 4 + 1]),
                f32::from(rgba[index * 4 + 2]),
            ]
        })
        .collect();

    for _ in 0..iterations {
        let mut sums = vec![[0f32; 3]; count];
        let mut counts = vec![0f32; count];
        for y in 0..height {
            for x in 0..width {
                let index = y * width + x;
                let mut neighbours = Vec::with_capacity(4);
                if y > 0 {
                    neighbours.push(index - width);
                }
                if y + 1 < height {
                    neighbours.push(index + width);
                }
                if x > 0 {
                    neighbours.push(index - 1);
                }
                if x + 1 < width {
                    neighbours.push(index + 1);
                }
                for neighbour in neighbours {
                    if valid[neighbour] {
                        for channel in 0..3 {
                            sums[index][channel] += rgb[neighbour][channel];
                        }
                        counts[index] += 1.0;
                    }
                }
            }
        }
        let fill: Vec<bool> = (0..count)
            .map(|index| !valid[index] && counts[index] > 0.0)
            .collect();
        if !fill.iter().any(|value| *value) {
            break;
        }
        for index in 0..count {
            if fill[index] {
                for channel in 0..3 {
                    rgb[index][channel] = sums[index][channel] / counts[index];
                }
            }
        }
        for index in 0..count {
            valid[index] |= fill[index];
        }
    }

    for index in 0..count {
        for channel in 0..3 {
            rgba[index * 4 + channel] = clamp_u8(rgb[index][channel].round_ties_even());
        }
    }
}

/// Computes the box radius of the three-pass Gaussian approximation, as Pillow's `_gaussian_blur_radius` does.
///
/// # Arguments
///
/// * `radius` - The Gaussian sigma in pixels.
/// * `passes` - The number of box passes.
///
/// # Returns
///
/// The fractional box radius. The intermediate values are `f32`, and `L` and `l` are computed in `f64` as the C code does.
fn gaussian_blur_radius(radius: f32, passes: u16) -> f32 {
    let sigma2: f32 = radius * radius / f32::from(passes);
    let big_l: f32 = narrow_f32((12.0_f64 * f64::from(sigma2) + 1.0_f64).sqrt());
    let l: f32 = narrow_f32(((f64::from(big_l) - 1.0_f64) / 2.0_f64).floor());
    let mut a: f32 = (2.0_f32 * l + 1.0_f32) * (l * (l + 1.0_f32) - 3.0_f32 * sigma2);
    a /= 6.0_f32 * (sigma2 - (l + 1.0_f32) * (l + 1.0_f32));
    l + a
}

/// Stores one rounded box sum into an output line, as Pillow's `SAVE` macro does: `(bulk + 2^23) >> 24`, truncated to a byte.
///
/// # Arguments
///
/// * `out` - The destination line.
/// * `x` - Index of the pixel to write.
/// * `bulk` - The fixed-point sum.
fn store_bulk(out: &mut [u8], x: usize, bulk: u32) {
    out[x] = (bulk.wrapping_add(1 << 23) >> 24) as u8;
}

/// Blurs one row or column of an 8-bit line with a box of fractional radius, as Pillow's `ImagingLineBoxBlur8` does.
///
/// Indices outside the line read its nearest edge pixel.
///
/// # Arguments
///
/// * `line_in` - The source line.
/// * `line_out` - The destination line, of the same length.
/// * `radius` - Integer part of the box radius.
/// * `edge_a` - `min(radius + 1, length)`.
/// * `edge_b` - `max(length - radius - 1, 0)`.
/// * `ww` - Fixed-point weight of the inner samples (`2^24` scale).
/// * `fw` - Fixed-point weight of the two partial samples at the box ends (`2^24` scale).
fn line_box_blur8(
    line_in: &[u8],
    line_out: &mut [u8],
    radius: usize,
    edge_a: usize,
    edge_b: usize,
    ww: u32,
    fw: u32,
) {
    let last = line_in.len() - 1;
    let at = |index: usize| u32::from(line_in[index.min(last)]);
    let first_px = at(0);
    let last_px = at(last);

    let radius_u32 = u32::try_from(radius).unwrap_or(u32::MAX);
    let tail_pad_u32 = u32::try_from(radius + 1 - edge_a).unwrap_or(u32::MAX);
    let mut acc = first_px.wrapping_mul(radius_u32 + 1);
    for x in 0..edge_a.saturating_sub(1) {
        acc = acc.wrapping_add(at(x));
    }
    acc = acc.wrapping_add(last_px.wrapping_mul(tail_pad_u32));

    if edge_a <= edge_b {
        for x in 0..edge_a {
            acc = acc.wrapping_add(at(x + radius)).wrapping_sub(first_px);
            let bulk = acc
                .wrapping_mul(ww)
                .wrapping_add(first_px.wrapping_add(at(x + radius + 1)).wrapping_mul(fw));
            store_bulk(line_out, x, bulk);
        }
        for x in edge_a..edge_b {
            let left_px = at(x.saturating_sub(radius + 1));
            acc = acc.wrapping_add(at(x + radius)).wrapping_sub(left_px);
            let bulk = acc
                .wrapping_mul(ww)
                .wrapping_add(left_px.wrapping_add(at(x + radius + 1)).wrapping_mul(fw));
            store_bulk(line_out, x, bulk);
        }
        for x in edge_b..=last {
            let left_px = at(x.saturating_sub(radius + 1));
            acc = acc.wrapping_add(last_px).wrapping_sub(left_px);
            let bulk = acc
                .wrapping_mul(ww)
                .wrapping_add(left_px.wrapping_add(last_px).wrapping_mul(fw));
            store_bulk(line_out, x, bulk);
        }
    } else {
        for x in 0..edge_b {
            acc = acc.wrapping_add(at(x + radius)).wrapping_sub(first_px);
            let bulk = acc
                .wrapping_mul(ww)
                .wrapping_add(first_px.wrapping_add(at(x + radius + 1)).wrapping_mul(fw));
            store_bulk(line_out, x, bulk);
        }
        for x in edge_b..edge_a {
            acc = acc.wrapping_add(last_px).wrapping_sub(first_px);
            let bulk = acc
                .wrapping_mul(ww)
                .wrapping_add(first_px.wrapping_add(last_px).wrapping_mul(fw));
            store_bulk(line_out, x, bulk);
        }
        for x in edge_a..=last {
            let left_px = at(x.saturating_sub(radius + 1));
            acc = acc.wrapping_add(last_px).wrapping_sub(left_px);
            let bulk = acc
                .wrapping_mul(ww)
                .wrapping_add(left_px.wrapping_add(last_px).wrapping_mul(fw));
            store_bulk(line_out, x, bulk);
        }
    }
}

/// Applies one horizontal box pass of fractional radius to every row of an 8-bit image, as Pillow's
/// `ImagingHorizontalBoxBlur` does.
///
/// # Arguments
///
/// * `data` - The image, row-major, one byte per pixel.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
/// * `float_radius` - The fractional box radius.
///
/// # Returns
///
/// The blurred image, same size.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn horizontal_box_blur(data: &[u8], width: usize, height: usize, float_radius: f32) -> Vec<u8> {
    let radius = float_radius.max(0.0) as usize;
    let ww = (16_777_216.0_f32 / (float_radius * 2.0_f32 + 1.0_f32)) as u32;
    let radius_u32 = u32::try_from(radius).unwrap_or(0);
    let fw = ((1u32 << 24) - (radius_u32 * 2 + 1) * ww) / 2;
    let edge_a = (radius + 1).min(width);
    let edge_b = width.saturating_sub(radius + 1);
    let mut out = vec![0u8; data.len()];
    for y in 0..height {
        let row = &data[y * width..(y + 1) * width];
        line_box_blur8(
            row,
            &mut out[y * width..(y + 1) * width],
            radius,
            edge_a,
            edge_b,
            ww,
            fw,
        );
    }
    out
}

/// Transposes an 8-bit image: the result has `height` columns and `width` rows.
///
/// # Arguments
///
/// * `data` - The image, row-major.
/// * `width` - Width of the source in pixels.
/// * `height` - Height of the source in pixels.
///
/// # Returns
///
/// The transposed image, row-major, `height` pixels wide.
fn transpose(data: &[u8], width: usize, height: usize) -> Vec<u8> {
    let mut out = vec![0u8; data.len()];
    for y in 0..height {
        for x in 0..width {
            out[x * height + y] = data[y * width + x];
        }
    }
    out
}

/// Blurs an 8-bit single-channel image with a Gaussian of sigma `radius`, as Pillow's `ImageFilter.GaussianBlur` does.
///
/// The blur is `passes` horizontal box passes, then `passes` vertical box passes done as horizontal passes on the transposed
/// image.
///
/// # Arguments
///
/// * `data` - The image, row-major, one byte per pixel.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
/// * `radius` - The Gaussian sigma in pixels.
/// * `passes` - Number of box passes per direction.
///
/// # Returns
///
/// The blurred image, same size.
pub(crate) fn gaussian_blur_l8(
    data: &[u8],
    width: usize,
    height: usize,
    radius: f32,
    passes: u16,
) -> Vec<u8> {
    let box_radius = gaussian_blur_radius(radius, passes);
    if box_radius == 0.0 {
        return data.to_vec();
    }
    let mut image = data.to_vec();
    for _ in 0..passes {
        image = horizontal_box_blur(&image, width, height, box_radius);
    }
    let mut transposed = transpose(&image, width, height);
    for _ in 0..passes {
        transposed = horizontal_box_blur(&transposed, height, width, box_radius);
    }
    transpose(&transposed, height, width)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_argb_blp(bgra: [u8; 4]) -> Vec<u8> {
        let mut out = vec![0u8; 148 + 4];
        out[0..4].copy_from_slice(b"BLP2");
        out[4..8].copy_from_slice(&1u32.to_le_bytes());
        out[8] = 3;
        out[9] = 8;
        out[12..16].copy_from_slice(&1u32.to_le_bytes());
        out[16..20].copy_from_slice(&1u32.to_le_bytes());
        out[20..24].copy_from_slice(&148u32.to_le_bytes());
        out[148..152].copy_from_slice(&bgra);
        out
    }

    #[test]
    fn texture_cache_tracks_states_and_trims_to_budget() {
        let mut cache = TextureCache::new(TEXTURE_BYTES);
        let blp = synthetic_argb_blp([10, 20, 30, 255]);
        cache.insert_blp(1, &blp);
        cache.insert_blp(2, &blp);
        cache.insert_blp(3, b"invalid");
        cache.mark_unavailable(4);

        assert!(cache.contains(1));
        assert!(matches!(cache.get(1), Some(CachedTexture::Ready(_))));
        assert!(matches!(cache.get(3), Some(CachedTexture::Failed(_))));
        assert!(matches!(cache.get(4), Some(CachedTexture::Unavailable)));
        assert_eq!(cache.bytes(), TEXTURE_BYTES * 2);

        let keep = HashSet::from([2_u32]);
        cache.trim(&keep);
        assert_eq!(cache.bytes(), TEXTURE_BYTES);
        assert!(!cache.contains(1));
        assert!(cache.contains(2));
        assert!(cache.contains(3));
        assert!(cache.contains(4));
    }

    #[test]
    fn bleed_edge_rgb_fills_transparent_neighbors_without_changing_opaque() {
        let mut rgba = vec![200, 100, 50, 255, 0, 0, 0, 0];
        bleed_edge_rgb(&mut rgba, 2, 1, 1);
        assert_eq!(&rgba[0..4], &[200, 100, 50, 255]);
        assert_eq!(&rgba[4..8], &[200, 100, 50, 0]);
    }

    fn iff_chunk(id: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&[id[3], id[2], id[1], id[0]]);
        out.extend_from_slice(&u32::try_from(payload.len()).expect("u32").to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn synthetic_tex0_and_root(
        hole_chunk0: bool,
        z_chunk0: f32,
        chunk0_mccv: Option<[u8; 4]>,
    ) -> (Vec<u8>, Vec<u8>) {
        let mut mcly = Vec::new();
        mcly.extend_from_slice(&0u32.to_le_bytes());
        mcly.extend_from_slice(&0u32.to_le_bytes());
        mcly.extend_from_slice(&0u32.to_le_bytes());
        mcly.extend_from_slice(&0u32.to_le_bytes());
        mcly.extend_from_slice(&1u32.to_le_bytes());
        mcly.extend_from_slice(&0x100u32.to_le_bytes());
        mcly.extend_from_slice(&0u32.to_le_bytes());
        mcly.extend_from_slice(&0u32.to_le_bytes());
        let mut c0 = iff_chunk(*b"MCLY", &mcly);
        c0.extend_from_slice(&iff_chunk(*b"MCAL", &vec![128u8; CHUNK_PX * CHUNK_PX]));

        let mut tex0 = iff_chunk(*b"MDID", &[1, 0, 0, 0, 2, 0, 0, 0]);
        for _ in 0..CHUNK_COUNT - 1 {
            tex0.extend_from_slice(&iff_chunk(*b"MCNK", &c0));
        }
        tex0.extend_from_slice(&iff_chunk(*b"MCNK", &[]));

        let mut root = Vec::new();
        for idx in 0..CHUNK_COUNT {
            let mut hdr = vec![0u8; 128];
            let z = if idx == 0 { z_chunk0 } else { 20.0 };
            hdr[0x70..0x74].copy_from_slice(&z.to_le_bytes());
            if idx == 0 && hole_chunk0 {
                hdr[0x3C..0x3E].copy_from_slice(&1u16.to_le_bytes());
            }
            if idx == 0
                && let Some(color) = chunk0_mccv
            {
                let mut mccv = Vec::with_capacity(145 * 4);
                for _ in 0..145 {
                    mccv.extend_from_slice(&color);
                }
                hdr.extend_from_slice(&iff_chunk(*b"MCCV", &mccv));
            }
            root.extend_from_slice(&iff_chunk(*b"MCNK", &hdr));
        }
        (tex0, root)
    }

    #[test]
    fn compose_adt_bakes_hd_masks_holes_heights_voids_and_falls_back() {
        let mut cache = TextureCache::new(TEXTURE_BYTES * 4);
        cache.insert_blp(1, &synthetic_argb_blp([0, 0, 200, 255]));
        cache.insert_blp(2, &synthetic_argb_blp([200, 0, 0, 255]));
        let (hole_tex0, hole_root) = synthetic_tex0_and_root(true, 20.0, None);
        let hole_only = compose_adt(&AdtInputs {
            tex0: Some(&hole_tex0),
            root: Some(&hole_root),
            cache: &cache,
            fallback_minimap: None,
            min_terrain_z: None,
            mccv_void_fade: None,
            liquid_cells: None,
            liquid_depths: None,
        })
        .expect("compose hole only");
        assert!(hole_only.notices.is_empty());
        assert_eq!(hole_only.quadrants[0].dimensions(), (512, 512));
        // Hole bit 0 clears (0, 0) while leaving chunk-0 interior and chunk-1 opaque; chunk 255 exercises fade_void_black.
        assert_eq!(hole_only.quadrants[0].get_pixel(0, 0).0[3], 0);
        assert_eq!(hole_only.quadrants[0].get_pixel(32, 32).0[3], 255);
        assert_eq!(hole_only.quadrants[0].get_pixel(96, 32).0[3], 255);
        assert_eq!(hole_only.quadrants[3].get_pixel(511, 511).0[3], 0);

        let (height_tex0, height_root) = synthetic_tex0_and_root(false, -5.0, None);
        let height_only = compose_adt(&AdtInputs {
            tex0: Some(&height_tex0),
            root: Some(&height_root),
            cache: &cache,
            fallback_minimap: None,
            min_terrain_z: Some(0.0),
            mccv_void_fade: None,
            liquid_cells: None,
            liquid_depths: None,
        })
        .expect("compose height only");
        assert!(height_only.notices.is_empty());
        assert_eq!(height_only.quadrants[0].get_pixel(32, 32).0[3], 0);
        assert_eq!(height_only.quadrants[0].get_pixel(96, 32).0[3], 255);

        let (mccv_tex0, mccv_root) = synthetic_tex0_and_root(false, 20.0, Some([40, 40, 40, 255]));
        let mccv_only = compose_adt(&AdtInputs {
            tex0: Some(&mccv_tex0),
            root: Some(&mccv_root),
            cache: &cache,
            fallback_minimap: None,
            min_terrain_z: None,
            mccv_void_fade: Some((0.2, 0.6)),
            liquid_cells: None,
            liquid_depths: None,
        })
        .expect("compose mccv only");
        assert!(mccv_only.notices.is_empty());
        let mccv_alpha = mccv_only.quadrants[0].get_pixel(32, 32).0[3];
        assert!(mccv_alpha > 0 && mccv_alpha < 120);
        assert_eq!(mccv_only.quadrants[0].get_pixel(96, 32).0[3], 255);

        // Missing HD files fall back to minimap; missing both errors.
        let mini = synthetic_argb_blp([40, 80, 120, 255]);
        let fallback = compose_adt(&AdtInputs {
            tex0: Some(b"bad"),
            root: Some(b"bad"),
            cache: &cache,
            fallback_minimap: Some(&mini),
            min_terrain_z: Some(0.0),
            mccv_void_fade: None,
            liquid_cells: None,
            liquid_depths: None,
        })
        .expect("fallback");
        assert_eq!(fallback.notices.len(), 3);
        assert!(
            compose_adt(&AdtInputs {
                tex0: None,
                root: None,
                cache: &cache,
                fallback_minimap: None,
                min_terrain_z: None,
                mccv_void_fade: None,
                liquid_cells: None,
                liquid_depths: None,
            })
            .is_err()
        );

        let blur = gaussian_blur_l8(&[0, 255, 0, 255], 2, 2, 1.0, 3);
        assert_eq!(blur.len(), 4);
        assert_eq!(blur[0], blur[2]);
        assert_eq!(blur[1], blur[3]);
        assert!(blur[0] > 0 && blur[0] < blur[1] && blur[1] < 255);
        assert!((i32::from(blur[0]) + i32::from(blur[1]) - 255).abs() <= 1);
        assert_eq!(
            gaussian_blur_l8(&[1, 2, 3, 4], 2, 2, 0.0, 3),
            vec![1, 2, 3, 4]
        );
    }
}
