//! `ImpostorBaker`: the device-sharing entry point. One wgpu device serves every rayon worker; GPU submits are
//! serialised inside [`Renderer`], while the CPU work (mesh assembly, dilation, mips, AO, UASTC encoding) runs in
//! parallel across species and pages.
//!
//! Port of the page loop of `impostor.py` (`bake_species_atlas`, `bake_page`, `bake_foliage_pages`). The Python process
//! pool becomes rayon tasks; the per-worker CASC handle becomes the `loader` closure that the CLI provides.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rayon::prelude::*;

use crate::error::{ImpostorError, Result, io_error};
use crate::gpu::Renderer;
use crate::mesh::SpeciesMesh;
use crate::mips::{Level, alpha_weighted_mips, dilate};
use crate::page::{PageOptions, pack_page, write_page};
use crate::types::{LevelStack, PageInfo, PageSpecies, SpeciesAtlas};
use crate::uastc::BasisCompressor;

/// Pixels dilated outward from the opaque texels of every layer (`_dilate(..., 4)` in Python).
pub const DILATE_ITERATIONS: usize = 4;

/// Settings of one bake, shared by every page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BakeSettings {
    /// Tile size in pixels (square).
    pub size: u32,
    /// Views per side of the octahedral grid (at least two).
    pub views: u32,
    /// Maximum layers per page.
    pub max_layers: u32,
    /// Also write the raw RGBA8 base levels of each page.
    pub write_bin: bool,
    /// Encoder threads for the Basis Universal encoder.
    pub thread_count: u32,
}

impl BakeSettings {
    /// The page-writing options derived from these settings.
    ///
    /// # Returns
    ///
    /// The [`PageOptions`] of this bake.
    fn page_options(&self) -> PageOptions {
        PageOptions {
            views: self.views,
            max_layers: self.max_layers,
            write_bin: self.write_bin,
            thread_count: self.thread_count,
        }
    }
}

/// Progress callback of [`ImpostorBaker::bake_foliage_pages`]: `(done, total, page)`, where `page` is set when a page
/// has just been written.
pub type ProgressFn = dyn Fn(usize, usize, Option<&PageInfo>) + Sync;

/// Bakes impostor atlases on one shared headless wgpu device and writes the KTX2 pages.
pub struct ImpostorBaker {
    /// The shared device, pipeline and submit gate.
    renderer: Renderer,
    /// The Basis Universal encoder used for every page.
    compressor: Arc<dyn BasisCompressor>,
}

impl ImpostorBaker {
    /// Creates the headless device and the impostor pipeline.
    ///
    /// # Arguments
    ///
    /// * `compressor` - The Basis Universal encoder (an implementation of [`BasisCompressor`]).
    ///
    /// # Returns
    ///
    /// A baker that can be shared between rayon workers by reference.
    ///
    /// # Errors
    ///
    /// Returns [`ImpostorError::Gpu`] when no headless adapter or device is available.
    pub fn new(compressor: Arc<dyn BasisCompressor>) -> Result<Self> {
        let started = Instant::now();
        let renderer = Renderer::new()?;
        tracing::info!(
            event = "foliage.gpu_ready",
            seconds = started.elapsed().as_secs_f64(),
            "foliage.gpu_ready"
        );
        Ok(Self {
            renderer,
            compressor,
        })
    }

    /// Renders one species' views and generates its alpha-weighted mip chains (`bake_species_atlas` in Python).
    ///
    /// Every layer's transparent texels are dilated from the opaque ones (albedo RGB and surface), then the layers are
    /// reduced to mips. The GPU part is serialised; the dilation and the mips run in parallel over layers.
    ///
    /// # Arguments
    ///
    /// * `mesh` - The species mesh from [`crate::mesh::build_species_mesh`].
    /// * `size` - Tile size in pixels.
    /// * `views` - Views per side.
    ///
    /// # Returns
    ///
    /// The albedo and surface level stacks, each level covering every layer.
    ///
    /// # Errors
    ///
    /// Returns the GPU errors of the renderer, or [`ImpostorError::InvalidInput`] when the layers disagree on the
    /// number of mip levels.
    pub fn bake_species_atlas(
        &self,
        mesh: &SpeciesMesh,
        size: u32,
        views: u32,
    ) -> Result<SpeciesAtlas> {
        let started = Instant::now();
        let rendered = self.renderer.render_species(mesh, size, views)?;
        let layers = (views * views) as usize;
        let side = size as usize;
        let layer_bytes = side * side * 4;
        let per_layer: Vec<(Vec<Level>, Vec<Level>)> = (0..layers)
            .into_par_iter()
            .map(|layer| {
                let start = layer * layer_bytes;
                let mut albedo = rendered.albedo[start..start + layer_bytes].to_vec();
                let mut surface = rendered.surface[start..start + layer_bytes].to_vec();
                let mask: Vec<bool> = (0..side * side)
                    .map(|pixel| albedo[pixel * 4 + 3] > 0)
                    .collect();
                if mask.iter().any(|&opaque| opaque) {
                    dilate(&mut albedo, side, side, 4, 3, &mask, DILATE_ITERATIONS);
                    dilate(&mut surface, side, side, 4, 4, &mask, DILATE_ITERATIONS);
                }
                alpha_weighted_mips(&albedo, &surface, side, side)
            })
            .collect();

        let level_count = per_layer.first().map_or(0, |(albedo, _)| albedo.len());
        if per_layer
            .iter()
            .any(|(albedo, surface)| albedo.len() != level_count || surface.len() != level_count)
        {
            return Err(ImpostorError::InvalidInput(
                "layers disagree on the number of mip levels".to_owned(),
            ));
        }
        let mut albedo_levels = Vec::with_capacity(level_count);
        let mut surface_levels = Vec::with_capacity(level_count);
        for level in 0..level_count {
            albedo_levels.push(stack_level(&per_layer, level, true, layers));
            surface_levels.push(stack_level(&per_layer, level, false, layers));
        }
        tracing::debug!(
            event = "foliage.species_atlas",
            layers,
            size,
            levels = level_count,
            seconds = started.elapsed().as_secs_f64(),
            "foliage.species_atlas"
        );
        Ok(SpeciesAtlas {
            albedo: albedo_levels,
            surface: surface_levels,
        })
    }

    /// Bakes one page: renders and mips every species, packs them and writes the two KTX2 arrays.
    ///
    /// # Arguments
    ///
    /// * `page_index` - Page index.
    /// * `species` - Species assigned to the page.
    /// * `loader` - Produces the species mesh (the CLI reads the M2, the skin and the textures).
    /// * `out_dir` - The `foliage/pages` directory.
    /// * `settings` - Bake settings.
    ///
    /// # Returns
    ///
    /// The written page metadata.
    ///
    /// # Errors
    ///
    /// Returns the errors of the loader, the bake, the packing and the page writer.
    pub fn bake_page<L>(
        &self,
        page_index: u32,
        species: &[PageSpecies],
        loader: &L,
        out_dir: &Path,
        settings: &BakeSettings,
    ) -> Result<PageInfo>
    where
        L: Fn(&PageSpecies) -> Result<SpeciesMesh> + Sync,
    {
        let _span = tracing::info_span!(
            "foliage.bake_page",
            page = page_index,
            species = species.len()
        )
        .entered();
        let started = Instant::now();
        let outcome = self.bake_page_inner(page_index, species, loader, out_dir, settings);
        match &outcome {
            Ok(info) => tracing::info!(
                event = "foliage.page_written",
                page = page_index,
                layers = info.layers,
                albedo_bytes = info.albedo_bytes,
                surface_bytes = info.surface_bytes,
                seconds = started.elapsed().as_secs_f64(),
                "foliage.page_written"
            ),
            Err(error) => tracing::error!(
                event = "foliage.page_failed",
                page = page_index,
                error = %error,
                "foliage.page_failed"
            ),
        }
        outcome
    }

    /// The body of [`Self::bake_page`], without logging.
    ///
    /// # Arguments
    ///
    /// * `page_index` - Page index.
    /// * `species` - Species assigned to the page.
    /// * `loader` - Produces the species mesh.
    /// * `out_dir` - The `foliage/pages` directory.
    /// * `settings` - Bake settings.
    ///
    /// # Returns
    ///
    /// The written page metadata.
    ///
    /// # Errors
    ///
    /// Returns the errors of the loader, the bake, the packing and the page writer.
    fn bake_page_inner<L>(
        &self,
        page_index: u32,
        species: &[PageSpecies],
        loader: &L,
        out_dir: &Path,
        settings: &BakeSettings,
    ) -> Result<PageInfo>
    where
        L: Fn(&PageSpecies) -> Result<SpeciesMesh> + Sync,
    {
        let mut atlases = Vec::with_capacity(species.len());
        for item in species {
            let started = Instant::now();
            let mesh = loader(item)?;
            let atlas = self.bake_species_atlas(&mesh, settings.size, settings.views)?;
            tracing::info!(
                event = "foliage.species_baked",
                fdid = item.fdid,
                index = item.index,
                page = page_index,
                triangles = mesh.triangles,
                seconds = started.elapsed().as_secs_f64(),
                "foliage.species_baked"
            );
            atlases.push(atlas);
        }
        let packed = pack_page(species, &atlases, settings.views, settings.max_layers)?;
        write_page(
            out_dir,
            page_index,
            &packed,
            settings.page_options(),
            self.compressor.as_ref(),
        )
    }

    /// Bakes and writes every page of the assigned species (`bake_foliage_pages` in Python, always in parallel).
    ///
    /// Species are grouped by page; pages run as rayon tasks, so the GPU work of different pages is interleaved and
    /// serialised by the renderer. The output directory is `tiles_dir/foliage/pages`.
    ///
    /// # Arguments
    ///
    /// * `species` - Assigned species, in any order.
    /// * `tiles_dir` - Root tile directory.
    /// * `settings` - Bake settings.
    /// * `loader` - Produces each species mesh.
    /// * `progress` - Optional callback `(done, total, page)`, called after every written page.
    ///
    /// # Returns
    ///
    /// One [`PageInfo`] per written page, sorted by page index.
    ///
    /// # Errors
    ///
    /// Returns [`ImpostorError::Io`] when the output directory cannot be created, or the first page error.
    pub fn bake_foliage_pages<L>(
        &self,
        species: &[PageSpecies],
        tiles_dir: &Path,
        settings: &BakeSettings,
        loader: &L,
        progress: Option<&ProgressFn>,
    ) -> Result<Vec<PageInfo>>
    where
        L: Fn(&PageSpecies) -> Result<SpeciesMesh> + Sync,
    {
        let out_dir = tiles_dir.join("foliage").join("pages");
        fs::create_dir_all(&out_dir).map_err(|source| io_error(&out_dir, source))?;

        let mut by_page: Vec<(u32, Vec<PageSpecies>)> = Vec::new();
        let mut sorted = species.to_vec();
        sorted.sort_by_key(|item| (item.page, item.layer_base));
        for item in sorted {
            match by_page.last_mut() {
                Some((page, members)) if *page == item.page => members.push(item),
                _ => by_page.push((item.page, vec![item])),
            }
        }

        let total = species.len();
        let pages_total = by_page.len();
        let done = AtomicUsize::new(0);
        let started = Instant::now();
        let results: Result<Vec<PageInfo>> = by_page
            .into_par_iter()
            .map(|(page_index, members)| {
                let info = self.bake_page(page_index, &members, loader, &out_dir, settings)?;
                let finished = done.fetch_add(members.len(), Ordering::SeqCst) + members.len();
                tracing::info!(
                    event = "foliage.bake_progress",
                    done = finished,
                    total,
                    page = page_index,
                    pages = pages_total,
                    seconds = started.elapsed().as_secs_f64(),
                    "foliage.bake_progress"
                );
                if let Some(callback) = progress {
                    callback(finished, total, Some(&info));
                }
                Ok(info)
            })
            .collect();
        let mut pages = results?;
        pages.sort_by_key(|info| info.index);
        Ok(pages)
    }
}

/// Stacks one mip level of every layer into a [`LevelStack`].
///
/// # Arguments
///
/// * `per_layer` - Mip chains of every layer, `(albedo, surface)`, in layer order.
/// * `level` - The mip level to stack.
/// * `albedo` - `true` to stack the albedo levels, `false` for the surface levels.
/// * `layers` - Number of layers.
///
/// # Returns
///
/// The stacked level, layer-major.
fn stack_level(
    per_layer: &[(Vec<Level>, Vec<Level>)],
    level: usize,
    albedo: bool,
    layers: usize,
) -> LevelStack {
    let first = per_layer
        .first()
        .map(|(a, s)| if albedo { &a[level] } else { &s[level] });
    let (width, height) = first.map_or((0, 0), |item| (item.width, item.height));
    let mut data = Vec::with_capacity(layers * width * height * 4);
    for (layer_albedo, layer_surface) in per_layer {
        let source = if albedo {
            &layer_albedo[level]
        } else {
            &layer_surface[level]
        };
        data.extend_from_slice(&source.data);
    }
    LevelStack {
        layers: layers as u32,
        width: width as u32,
        height: height as u32,
        data,
    }
}
