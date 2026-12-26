//! Foliage impostor baker: headless wgpu atlas rendering, alpha-weighted mips, hemisphere AO and Basis Universal UASTC
//! KTX2 pages.
//!
//! Port of `importer/src/wowmap_import/impostor.py`. The crate performs GPU work and writes files, so it sits beside
//! the pure `bakers` crate and not inside it. CASC reads, M2 and BLP parsing and texture-FileDataID resolution stay
//! in `cli`, which hands this crate the decoded [`mesh::SpeciesTriangle`]s and textures.
//!
//! Modules:
//! - [`error`]: the error type;
//! - [`types`]: species placement, level stacks, species atlases and page metadata;
//! - [`rng`]: NumPy-compatible `default_rng`, for the AO ray jitter;
//! - [`mesh`]: species mesh assembly (atlas packing, centring, normals, bounds);
//! - [`ao`]: hemisphere ambient occlusion by ray casting over a BVH;
//! - [`mips`]: pixel dilation and alpha-weighted mip chains;
//! - [`math`]: matrix products, the OpenGL-to-WebGPU depth remap and the uniform layout;
//! - [`gpu`]: the headless wgpu renderer (crate-private);
//! - [`uastc`]: the Basis Universal encoding seam, transcoding to UASTC blocks and the KTX2 array writer;
//! - [`page`]: page packing and page files;
//! - [`baker`]: [`baker::ImpostorBaker`], the device-sharing entry point for rayon workers.

#![deny(missing_docs)]
// The impostor bake ports the Python/NumPy math one to one; these style lints do not change its behaviour.
#![allow(
    clippy::similar_names,
    clippy::doc_markdown,
    clippy::must_use_candidate,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::type_complexity,
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::needless_range_loop,
    clippy::unreadable_literal,
    clippy::too_many_arguments
)]

pub mod ao;
pub mod baker;
pub mod error;
pub mod math;
pub mod mesh;
pub mod mips;
pub mod page;
pub mod rng;
pub mod types;
pub mod uastc;

mod gpu;

pub use baker::{BakeSettings, ImpostorBaker, ProgressFn};
pub use error::{ImpostorError, Result};
pub use gpu::ALPHA_CLAMP;
pub use mesh::{MeshBounds, SpeciesMesh, SpeciesTriangle, build_species_mesh};
pub use page::PackedPage;
pub use types::{LevelStack, PageInfo, PageSpecies, SpeciesAtlas};
pub use uastc::{BasisCompressor, BasisRequest, UASTC_LEVEL, uastc_dfd, write_ktx2_array};
