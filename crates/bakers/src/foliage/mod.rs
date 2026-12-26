//! Foliage bakers: `WTI1` instance tiles, the stable species hash, near-camera `WMSH` meshes with their atlas WebP, the
//! Zstd repack of the impostor pages, the impostor math and the ambient occlusion.
//!
//! Port of the pure parts of the Python importer's foliage code (`foliage.py`, `foliage_mesh.py`, `foliage_repack.py`,
//! `impostor.py`, `foliage_import.py`). The census, the CASC reads, the M2 parsing and the rendering of the impostor atlases
//! live in the `cli` crate and in `wowread`.

pub mod import_plan;
pub mod impostor_math;
pub mod lod0;
pub mod mesh;
pub mod repack;
pub mod vertex_ao;
pub mod wti;
