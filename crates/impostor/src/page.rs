//! KTX2 page packing and writing (port of `pack_page` and the file part of `pack_page` in `impostor.py`).
//!
//! A page holds several species side by side: species `s` occupies the layers `layer_base .. layer_base + views²`
//! of every level. Each page is written as an albedo array (sRGB) and a surface array (linear), plus optional raw
//! RGBA8 base levels for the viewer fallback.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{ImpostorError, Result, io_error};
use crate::types::{LevelStack, PageInfo, PageSpecies, SpeciesAtlas};
use crate::uastc::{BasisCompressor, write_ktx2_array};

/// The packed mip chains of one page, before they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedPage {
    /// Number of layers the page uses (the highest species layer end).
    pub layers: u32,
    /// Packed albedo levels, base first.
    pub albedo: Vec<LevelStack>,
    /// Packed surface levels, base first.
    pub surface: Vec<LevelStack>,
}

/// Writes `bytes` to `path` through a `.part` file that is renamed on success.
///
/// # Arguments
///
/// * `path` - Destination file. Its parent directory is created when missing.
/// * `bytes` - The complete file content.
///
/// # Errors
///
/// Returns [`ImpostorError::Io`] when the directory cannot be created, the part file cannot be written or the rename
/// fails.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
    }
    let part: PathBuf = {
        let mut name = path.as_os_str().to_owned();
        name.push(".part");
        PathBuf::from(name)
    };
    fs::write(&part, bytes).map_err(|source| io_error(&part, source))?;
    fs::rename(&part, path).map_err(|source| io_error(path, source))?;
    Ok(())
}

/// Packs several species atlases into one set of page level stacks.
///
/// Every species must fit the page (`layer_base + views²` at most `max_layers`). Level `l` of the page uses the
/// size of the first species that has that level, and each species' level is copied into its layer range.
///
/// # Arguments
///
/// * `species` - Species assigned to the page, in the same order as `atlases`.
/// * `atlases` - The baked atlas of each species.
/// * `views` - Views per side of the octahedral grid.
/// * `max_layers` - Maximum layers per page.
///
/// # Returns
///
/// The packed albedo and surface levels and the layer count.
///
/// # Errors
///
/// Returns [`ImpostorError::InvalidInput`] when a species overflows the page, the lists differ in length, or a species'
/// level does not have the size of the page level.
pub fn pack_page(
    species: &[PageSpecies],
    atlases: &[SpeciesAtlas],
    views: u32,
    max_layers: u32,
) -> Result<PackedPage> {
    if species.len() != atlases.len() {
        return Err(ImpostorError::InvalidInput(
            "species and atlases differ in length".to_owned(),
        ));
    }
    let layers_per_species = views * views;
    let mut layers_total = 0u32;
    for item in species {
        let end = item.layer_base + layers_per_species;
        if end > max_layers {
            return Err(ImpostorError::InvalidInput(format!(
                "species {} overflows page {}",
                item.fdid, item.page
            )));
        }
        layers_total = layers_total.max(end);
    }
    let levels = atlases
        .iter()
        .map(|atlas| atlas.albedo.len())
        .max()
        .unwrap_or(0);
    let mut albedo_page = Vec::with_capacity(levels);
    let mut surface_page = Vec::with_capacity(levels);
    for level in 0..levels {
        let Some(sample) = atlases.iter().find_map(|atlas| atlas.albedo.get(level)) else {
            continue;
        };
        let (width, height) = (sample.width, sample.height);
        let layer_bytes = width as usize * height as usize * 4;
        let mut albedo = vec![0u8; layers_total as usize * layer_bytes];
        let mut surface = vec![0u8; layers_total as usize * layer_bytes];
        for (item, atlas) in species.iter().zip(atlases.iter()) {
            let (Some(albedo_level), Some(surface_level)) =
                (atlas.albedo.get(level), atlas.surface.get(level))
            else {
                continue;
            };
            if albedo_level.width != width
                || albedo_level.height != height
                || albedo_level.data.len() != layers_per_species as usize * layer_bytes
                || surface_level.data.len() != albedo_level.data.len()
            {
                return Err(ImpostorError::InvalidInput(format!(
                    "species {} level {level} does not match the page level size",
                    item.fdid
                )));
            }
            let start = item.layer_base as usize * layer_bytes;
            let end = start + albedo_level.data.len();
            albedo[start..end].copy_from_slice(&albedo_level.data);
            surface[start..end].copy_from_slice(&surface_level.data);
        }
        albedo_page.push(LevelStack {
            layers: layers_total,
            width,
            height,
            data: albedo,
        });
        surface_page.push(LevelStack {
            layers: layers_total,
            width,
            height,
            data: surface,
        });
    }
    Ok(PackedPage {
        layers: layers_total,
        albedo: albedo_page,
        surface: surface_page,
    })
}

/// Settings that apply to every page of a bake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageOptions {
    /// Views per side of the octahedral grid.
    pub views: u32,
    /// Maximum layers per page.
    pub max_layers: u32,
    /// Also write the raw RGBA8 base levels (viewer fallback).
    pub write_bin: bool,
    /// Encoder threads for the Basis Universal encoder.
    pub thread_count: u32,
}

/// Writes one packed page: the albedo and surface KTX2 arrays and, when requested, their raw base levels.
///
/// File names are `NNNN_albedo.ktx2`, `NNNN_surface.ktx2`, `NNNN_albedo.bin` and `NNNN_surface.bin`, where `NNNN` is the
/// zero-padded page index. The `.bin` files hold the base level, layer-major, as `NumPy`'s `tofile` writes it.
///
/// # Arguments
///
/// * `out_dir` - The `foliage/pages` directory.
/// * `page_index` - Page index.
/// * `packed` - The packed page.
/// * `options` - Page settings.
/// * `compressor` - The Basis Universal encoder.
///
/// # Returns
///
/// The page metadata with the written sizes.
///
/// # Errors
///
/// Returns the errors of [`write_ktx2_array`] and [`write_atomic`].
pub fn write_page(
    out_dir: &Path,
    page_index: u32,
    packed: &PackedPage,
    options: PageOptions,
    compressor: &dyn BasisCompressor,
) -> Result<PageInfo> {
    let albedo_name = format!("{page_index:04}_albedo.ktx2");
    let surface_name = format!("{page_index:04}_surface.ktx2");
    let albedo_bytes = write_ktx2_array(
        &packed.albedo,
        &out_dir.join(&albedo_name),
        true,
        compressor,
        options.thread_count,
    )?;
    let surface_bytes = write_ktx2_array(
        &packed.surface,
        &out_dir.join(&surface_name),
        false,
        compressor,
        options.thread_count,
    )?;
    let (albedo_bin, surface_bin) = if options.write_bin {
        let albedo_bin = format!("{page_index:04}_albedo.bin");
        let surface_bin = format!("{page_index:04}_surface.bin");
        let (Some(albedo_base), Some(surface_base)) =
            (packed.albedo.first(), packed.surface.first())
        else {
            return Err(ImpostorError::InvalidInput(format!(
                "page {page_index} has no base level to write"
            )));
        };
        write_atomic(&out_dir.join(&albedo_bin), &albedo_base.data)?;
        write_atomic(&out_dir.join(&surface_bin), &surface_base.data)?;
        (albedo_bin, surface_bin)
    } else {
        (String::new(), String::new())
    };
    Ok(PageInfo {
        index: page_index,
        layers: packed.layers,
        albedo: albedo_name,
        surface: surface_name,
        albedo_bytes,
        surface_bytes,
        albedo_bin,
        surface_bin,
    })
}
