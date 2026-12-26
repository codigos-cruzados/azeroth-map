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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::{gl_to_wgpu_depth, mat4_mul, to_column_major};
    use crate::mips::{alpha_weighted_mips, dilate};
    use crate::page::pack_page;

    #[test]
    fn math_helpers_multiply_remap_depth_and_transpose() {
        let id = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        assert_eq!(mat4_mul(&id, &id), id);
        let remapped = gl_to_wgpu_depth(&id);
        assert_eq!(remapped[2][2], 0.5);
        assert_eq!(remapped[2][3], 0.5);
        let mut mat = id;
        mat[0][3] = 7.0;
        let col_major = to_column_major(&mat);
        assert_eq!(col_major[12], 7.0);
    }

    #[test]
    fn dilate_and_alpha_weighted_mips_preserve_edge_rgb() {
        let mut data = vec![200, 100, 50, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mask = [true, false, false, false];
        dilate(&mut data, 2, 2, 4, 3, &mask, 1);
        assert_eq!(&data[4..7], &[200, 100, 50]);

        let albedo = vec![200, 100, 50, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let surface = vec![128, 128, 200, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let (a_levels, s_levels) = alpha_weighted_mips(&albedo, &surface, 2, 2);
        assert_eq!(a_levels.len(), 2);
        assert_eq!(s_levels.len(), 2);
        assert_eq!(&a_levels[1].data[0..3], &[200, 100, 50]);
        assert!(a_levels[1].data[3] > 60 && a_levels[1].data[3] < 66);
    }

    #[test]
    fn pack_page_and_uastc_dfd_validate_layout_and_transfer() {
        let species = vec![PageSpecies {
            fdid: 1,
            index: 0,
            page: 0,
            layer_base: 0,
        }];
        let atlas = vec![SpeciesAtlas {
            albedo: vec![LevelStack {
                layers: 1,
                width: 2,
                height: 2,
                data: vec![9u8; 16],
            }],
            surface: vec![LevelStack {
                layers: 1,
                width: 2,
                height: 2,
                data: vec![7u8; 16],
            }],
        }];
        let packed = pack_page(&species, &atlas, 1, 2).expect("pack page");
        assert_eq!(packed.layers, 1);
        assert_eq!(packed.albedo[0].data, vec![9u8; 16]);
        assert!(pack_page(&species, &atlas, 2, 2).is_err());

        let srgb_dfd = uastc_dfd(true);
        let lin_dfd = uastc_dfd(false);
        assert_eq!(srgb_dfd.len(), 92);
        assert_eq!(lin_dfd.len(), 92);
        assert_ne!(srgb_dfd[14], lin_dfd[14]);
    }
}
