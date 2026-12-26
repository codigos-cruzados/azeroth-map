//! Pure transforms and encoders of the importer.
//!
//! The crate holds no I/O, no threads and no logging. The `cli` crate reads the inputs, calls these functions and
//! writes the outputs. Modules:
//! - `buildings`: pure `WMB2` v2/v3 mesh encoders, building texture exports (KTX2 and WebP), Lanczos resampler, LRU cache and foliage filter;
//! - `coast`: two-pass Chamfer coast distance field and `WCST` v1 encoder/decoder;
//! - `collision`: the pure collision gather of the navmesh bake (terrain triangles, impassable bands, hole chunks, ADT liquid cells, hazard sets and the input file list);
//! - `constants`: values shared with the engine (terrain exaggeration, height compensation, Terrain-RGB encoding);
//! - `coords`: conversions between WoW world yards, stitched world yards and WGS 84 degrees;
//! - `dem`: Terrain-RGB elevation tiles (`z0..z7`) of the DEM pyramid;
//! - `foliage`: `WTI1` instance tiles, `WMSH` near-camera meshes, impostor repack, impostor math and vertex AO;
//! - `liquid`: liquid classification, transparency masks, downhill flow and the RGB world liquid map;
//! - `maelstrom`: opaque RGB8 whirlpool texture packer for `world/maelstrom.png`;
//! - `points`: flight, transport and QuestieDB service points;
//! - `navsource`: the navmesh collision source of one collision gather (solid triangles, liquid surfaces, area paints and off-mesh links);
//! - `navcheck`: pure raw-collision checks of a navmesh path (wall hits and cliff drops);
//! - `error`: the error type of the encoders;
//! - `world`: the shared world grid, the continent layout and its validation;
//! - `tiles`: tile addressing, the world pyramid and the minimap split;
//! - `terrain_hd`: the HD terrain bake of one ADT (layer blending, shading, masks, quadrant cut and edge bleed);
//! - `terrain_rgb`: Terrain-RGB height encoding and the lossless PNG wrapper;
//! - `ktx2`: the KTX2 container with Zstd or Zlib supercompression per level;
//! - `meshopt`: pure meshoptimizer v0 vertex buffer and v1 index buffer codecs;
//! - `walk`: the pure `WWLK` v1 walkability overlay encoder, its Rust decoder and the golden fixture input;
//! - `webp`: lossy WebP encoding (fallback and export) and WebP decoding for the pyramid.

#![deny(missing_docs)]
// The bakers port numeric and binary encoders one to one from the Python importer; these style lints would only force
// renames and casts without changing behaviour.
#![allow(
    clippy::similar_names,
    clippy::doc_markdown,
    clippy::must_use_candidate,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::format_push_string,
    clippy::semicolon_if_nothing_returned,
    clippy::nonminimal_bool,
    clippy::type_complexity,
    clippy::single_match_else,
    clippy::too_many_lines,
    clippy::redundant_guards,
    clippy::many_single_char_names,
    clippy::needless_range_loop,
    clippy::unreadable_literal,
    clippy::match_same_arms,
    clippy::items_after_statements,
    clippy::wildcard_imports,
    clippy::struct_excessive_bools,
    clippy::too_many_arguments,
    clippy::option_if_let_else,
    clippy::manual_let_else,
    clippy::if_not_else
)]

pub mod buildings;
pub mod coast;
pub mod collision;
pub mod constants;
pub mod coords;
pub mod dem;
pub mod error;
pub mod foliage;
pub mod ktx2;
pub mod liquid;
pub mod maelstrom;
pub mod meshopt;
pub mod navcheck;
pub mod navsource;
pub mod points;
pub mod terrain_hd;
pub mod terrain_rgb;
pub mod tiles;
pub mod walk;
pub mod webp;
pub mod world;

pub use error::EncodeError;
