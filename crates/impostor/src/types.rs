//! Shared data types: species placement in a page, per-level image stacks, species atlases and page metadata.

use serde_json::{Map, Value};

/// One species' placement inside an atlas page (port of the fields of `FoliageSpecies` that the baker reads).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageSpecies {
    /// M2 `FileDataID`, used in error messages and logs.
    pub fdid: u32,
    /// Global species index, used in logs.
    pub index: u32,
    /// Atlas page index the species is assigned to.
    pub page: u32,
    /// First layer of this species inside the page.
    pub layer_base: u32,
}

/// One mip level of a layered image stack, stored as `(layers, height, width, 4)` RGBA8 bytes in row-major order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelStack {
    /// Number of array layers.
    pub layers: u32,
    /// Level width in texels.
    pub width: u32,
    /// Level height in texels.
    pub height: u32,
    /// Layer-major RGBA8 bytes, `layers * height * width * 4` long.
    pub data: Vec<u8>,
}

impl LevelStack {
    /// Byte length of one layer of this level.
    ///
    /// # Returns
    ///
    /// `width * height * 4`.
    #[must_use]
    pub fn layer_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

/// The albedo and surface mip chains of one baked species, each level covering all of the species' layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeciesAtlas {
    /// Alpha-weighted albedo levels, base first.
    pub albedo: Vec<LevelStack>,
    /// Alpha-weighted card-space surface levels (normal xy, depth, AO), base first.
    pub surface: Vec<LevelStack>,
}

/// Metadata of one written KTX2 page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageInfo {
    /// Page index.
    pub index: u32,
    /// Actual number of layers written (the highest species layer end).
    pub layers: u32,
    /// Albedo file name relative to `foliage/pages`.
    pub albedo: String,
    /// Surface file name relative to `foliage/pages`.
    pub surface: String,
    /// Written albedo file size in bytes (after Zstd).
    pub albedo_bytes: u64,
    /// Written surface file size in bytes (after Zstd).
    pub surface_bytes: u64,
    /// Raw RGBA8 albedo base level file name, empty when not written.
    pub albedo_bin: String,
    /// Raw RGBA8 surface base level file name, empty when not written.
    pub surface_bin: String,
}

impl PageInfo {
    /// Renders this page for `foliage/index.json`, with the same keys as the Python importer.
    ///
    /// # Returns
    ///
    /// A JSON object with `index`, `layers`, `albedo`, `surface`, `albedoBytes`, `surfaceBytes` and, when written,
    /// `albedoBin` and `surfaceBin`. Paths are prefixed with `pages/`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("index".to_owned(), Value::from(self.index));
        map.insert("layers".to_owned(), Value::from(self.layers));
        map.insert(
            "albedo".to_owned(),
            Value::from(format!("pages/{}", self.albedo)),
        );
        map.insert(
            "surface".to_owned(),
            Value::from(format!("pages/{}", self.surface)),
        );
        map.insert("albedoBytes".to_owned(), Value::from(self.albedo_bytes));
        map.insert("surfaceBytes".to_owned(), Value::from(self.surface_bytes));
        if !self.albedo_bin.is_empty() {
            map.insert(
                "albedoBin".to_owned(),
                Value::from(format!("pages/{}", self.albedo_bin)),
            );
        }
        if !self.surface_bin.is_empty() {
            map.insert(
                "surfaceBin".to_owned(),
                Value::from(format!("pages/{}", self.surface_bin)),
            );
        }
        Value::Object(map)
    }
}
