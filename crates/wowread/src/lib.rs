//! Pure parsers for the `WoW` client formats.
//!
//! The crate reads bytes only: inputs are byte slices, owned buffers or `Read + Seek` sources supplied by the caller.
//! It never touches the file system, the network, the environment, processes or threads. The `cli` crate performs all
//! I/O and passes the bytes in.
//!
//! Modules: `blte` (container decoding), `archive` and `index` (local CASC storage), `encoding` and `root` (content
//! key lookups), `casc` (the resolution facade), `build_info` (client build tables), `chunk` and `wdt` (IFF-style chunks
//! and the map descriptor), `adt` (terrain chunks of `_tex0.adt` and the root `.adt`), `listfile` (community listfile),
//! `blp` (texture decoding), `adt_objects` (`MODF` and `MDDF` placements of `_obj0.adt`), `wmo` (WMO root and group
//! render meshes), `m2` (M2 models and skins), `world_frame` (the per-map world frame F and its transforms), `limits`
//! (parse bounds), `adt_terrain` (raw terrain chunks), `mh2o` (water chunk), `wmo_collision` (WMO collision data) and
//! (`m2_collision`), `wdc5` (the client table container), `db2_tables` (typed rows of eight client tables),
//! `addon_cbor` (`QuestieDB` CBOR payloads) and `addon_questiedb` (`QuestieDB` NPC and spawn records).

#![deny(missing_docs)]

pub mod addon_cbor;
pub mod addon_questiedb;
pub mod adt;
pub mod adt_objects;
pub mod adt_terrain;
pub mod archive;
pub mod blp;
pub mod blte;
pub mod build_info;
pub mod casc;
pub mod chunk;
pub mod db2_tables;
pub mod encoding;
pub mod error;
pub mod index;
pub mod limits;
pub mod listfile;
pub mod m2;
pub mod m2_collision;
pub mod mh2o;
pub mod root;
pub mod wdc5;
pub mod wdt;
pub mod wmo;
pub mod wmo_collision;
pub mod world_frame;

mod bytes;
#[cfg(test)]
mod test_fixtures;

pub use error::{Result, WowReadError};

/// Length in bytes of a content key or an encoding key (MD5 digest).
pub const KEY_LEN: usize = 16;

/// A 16-byte content key or encoding key.
pub type Key = [u8; KEY_LEN];
