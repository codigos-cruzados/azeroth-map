//! `WTI1` foliage instance tiles and the stable species hash (port of `importer/src/wowmap_import/foliage.py`).
//!
//! A tile is a 64-byte header, a species table (16 bytes per entry), the instances (28 bytes each) and the draw groups
//! (12 bytes each), all little-endian and laid out contiguously. The header offsets are absolute from the start of the
//! tile. Every field range is checked before a byte is written, as the Python contract does.

use blake2::digest::consts::U4;
use blake2::{Blake2b, Digest};

use crate::error::EncodeError;

/// Four-byte magic that opens every instance tile.
pub const WTI_MAGIC: [u8; 4] = *b"WTI1";

/// Current `WTI1` binary contract version.
pub const WTI_VERSION: u16 = 1;

/// Byte length of the `WTI1` header.
pub const WTI_HEADER_BYTES: usize = 64;

/// Byte length of one `TreeInstance` record.
pub const TREE_INSTANCE_BYTES: usize = 28;

/// Byte length of one tile species-table entry.
pub const WTI_SPECIES_BYTES: usize = 16;

/// Byte length of one tile draw-group entry.
pub const WTI_GROUP_BYTES: usize = 12;

/// Bake contract version passed to [`species_hash`] by the importer.
pub const BAKE_VERSION: u16 = 1;

/// One tree-placement instance stored in a `WTI1` tile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TreeInstance {
    /// East offset from the tile centre in yards, stored as `float32`.
    pub rtc_x: f64,
    /// South offset from the tile centre in yards, stored as `float32`.
    pub rtc_y: f64,
    /// Up offset from the tile centre in yards, stored as `float32`.
    pub rtc_z: f64,
    /// Rotation in `0..65535`, mapped to `[0, 2π)`.
    pub yaw: u16,
    /// Global species index.
    pub species: u16,
    /// Uniform scale, must be finite and greater than zero.
    pub scale: f64,
    /// Variation seed for colour and wind.
    pub seed: u16,
    /// Bit field: bit 0 foliage, bit 1 shadow, bit 2 wind, bit 3 hero.
    pub flags: u8,
    /// Signed pixel-threshold bias.
    pub lod_bias: i8,
    /// Must be zero in version 1.
    pub reserved: u32,
}

/// One entry of the per-tile species table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileSpecies {
    /// Stable 32-bit hash of the species, see [`species_hash`].
    pub species_hash: u32,
    /// Index into the global `foliage/index.json` species table.
    pub global_species: u16,
    /// KTX2 atlas page index.
    pub page: u16,
    /// First layer of this species inside the page.
    pub layer_base: u32,
    /// Octahedral grid size, in `1..=32`.
    pub views_per_side: u8,
    /// `log2(tile_size)` in pixels, in `4..=12`.
    pub tile_size_log2: u8,
    /// Reserved species flags.
    pub flags: u16,
}

/// A contiguous instance range sharing one atlas page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileDrawGroup {
    /// KTX2 atlas page index.
    pub page: u16,
    /// First instance index in the tile.
    pub first_instance: u32,
    /// Number of instances in the range, greater than zero.
    pub instance_count: u32,
    /// Must be zero in version 1.
    pub reserved: u16,
}

/// A complete `WTI1` tile ready to encode.
#[derive(Debug, Clone, PartialEq)]
pub struct FoliageTile {
    /// World-grid ADT column (signed 16-bit in the header).
    pub tile_wx: i32,
    /// World-grid ADT row (signed 16-bit in the header).
    pub tile_wy: i32,
    /// Tile centre in world yards as `(x_east, y_south, z_up)`, stored as `float64`.
    pub center: (f64, f64, f64),
    /// Species table entries; must not be empty.
    pub species: Vec<TileSpecies>,
    /// Tree instances, with float32 RTC positions; must not be empty.
    pub instances: Vec<TreeInstance>,
    /// Contiguous page draw groups.
    pub groups: Vec<TileDrawGroup>,
    /// Header reserved word; must be zero in version 1.
    pub reserved: u64,
}

/// Returns the stable 32-bit species hash stored in [`TileSpecies::species_hash`].
///
/// The hash is the `BLAKE2b` digest (4 bytes) of `"{lowercase path}|{fdid}|{lod}|{bake_version}"`, read as a
/// little-endian integer. A zero digest is replaced by `1`, as the Python importer does.
///
/// # Arguments
///
/// * `file_data_id` - M2 `FileDataID`, a `u32`.
/// * `path` - Normalized client path of the M2; lowercased before hashing.
/// * `lod` - Selected skin LOD index, a `u16`.
/// * `bake_version` - Baker contract version, a `u16`.
///
/// # Returns
///
/// A non-zero `u32` hash.
#[must_use]
pub fn species_hash(file_data_id: u32, path: &str, lod: u16, bake_version: u16) -> u32 {
    let material = format!(
        "{}|{file_data_id}|{lod}|{bake_version}",
        path.to_lowercase()
    );
    let mut hasher = Blake2b::<U4>::new();
    hasher.update(material.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&digest);
    let value = u32::from_le_bytes(bytes);
    if value == 0 { 1 } else { value }
}

/// Converts a yaw value to radians.
///
/// # Arguments
///
/// * `yaw` - Integer yaw in `0..65535`.
///
/// # Returns
///
/// The angle in `[0, 2π)`.
#[must_use]
pub fn yaw_to_radians(yaw: u16) -> f64 {
    f64::from(yaw) * (2.0 * std::f64::consts::PI / 65536.0)
}

/// Converts radians to the nearest `WTI1` yaw value.
///
/// The angle is wrapped into `[0, 2π)` with the sign of the divisor (as Python's `%` does), scaled to 65536 steps,
/// rounded half to even (as Python's `round` does) and masked to 16 bits.
///
/// # Arguments
///
/// * `radians` - Angle in radians; must be finite.
///
/// # Returns
///
/// The yaw in `0..65535`.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `radians` is not finite.
pub fn radians_to_yaw(radians: f64) -> Result<u16, EncodeError> {
    check_finite(radians, "radians")?;
    let full = 2.0 * std::f64::consts::PI;
    let wrapped = radians.rem_euclid(full);
    let steps = (wrapped / full * 65536.0).round_ties_even();
    // Python masks the integer with 0xFFFF; the rounded value of a wrapped angle is at most 65536.
    let as_int = steps as i64;
    Ok((as_int & 0xFFFF) as u16)
}

/// Checks that a float is finite.
///
/// # Arguments
///
/// * `value` - The value to check.
/// * `name` - Field name for the error message.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the value is NaN or infinite.
fn check_finite(value: f64, name: &str) -> Result<(), EncodeError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(EncodeError::InvalidInput(format!(
            "{name} must be a finite number, got {value}"
        )))
    }
}

/// Checks that a value is finite both as `f64` and once stored as the `float32` of the wire format.
///
/// # Arguments
///
/// * `value` - The value to check.
/// * `name` - Field name for the error message.
/// * `positive` - Whether the value must also be strictly greater than zero.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the value is not finite as `f32`, or is not positive when required.
fn check_wire_float(value: f64, name: &str, positive: bool) -> Result<(), EncodeError> {
    check_finite(value, name)?;
    let narrowed = value as f32;
    if !narrowed.is_finite() {
        return Err(EncodeError::InvalidInput(format!(
            "{name} does not fit in float32, got {value}"
        )));
    }
    if positive && value <= 0.0 {
        return Err(EncodeError::InvalidInput(format!(
            "{name} must be > 0, got {value}"
        )));
    }
    Ok(())
}

/// Validates one instance.
///
/// # Arguments
///
/// * `instance` - The instance to validate.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a float is not finite or the scale is not positive, or when `reserved` is
/// not zero.
fn validate_instance(instance: &TreeInstance) -> Result<(), EncodeError> {
    check_wire_float(instance.rtc_x, "rtc_x", false)?;
    check_wire_float(instance.rtc_y, "rtc_y", false)?;
    check_wire_float(instance.rtc_z, "rtc_z", false)?;
    check_wire_float(instance.scale, "scale", true)?;
    if instance.reserved != 0 {
        return Err(EncodeError::InvalidInput(
            "instance.reserved must be zero in WTI1".to_owned(),
        ));
    }
    Ok(())
}

/// Validates one species-table entry.
///
/// # Arguments
///
/// * `entry` - The entry to validate.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `views_per_side` is outside `1..=32` or `tile_size_log2` is outside
/// `4..=12`.
fn validate_species(entry: &TileSpecies) -> Result<(), EncodeError> {
    if !(1..=32).contains(&entry.views_per_side) {
        return Err(EncodeError::InvalidInput(format!(
            "views_per_side must be in [1, 32], got {}",
            entry.views_per_side
        )));
    }
    if !(4..=12).contains(&entry.tile_size_log2) {
        return Err(EncodeError::InvalidInput(format!(
            "tile_size_log2 must be in [4, 12], got {}",
            entry.tile_size_log2
        )));
    }
    Ok(())
}

/// Validates one draw group against the instance count of its tile.
///
/// # Arguments
///
/// * `group` - The group to validate.
/// * `instance_count` - Number of instances in the tile.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `reserved` is not zero, the count is zero, or the range exceeds the
/// instance count.
fn validate_group(group: &TileDrawGroup, instance_count: u64) -> Result<(), EncodeError> {
    if group.reserved != 0 {
        return Err(EncodeError::InvalidInput(
            "group.reserved must be zero in WTI1".to_owned(),
        ));
    }
    if group.instance_count == 0 {
        return Err(EncodeError::InvalidInput(
            "group.instance_count must be > 0".to_owned(),
        ));
    }
    let end = u64::from(group.first_instance) + u64::from(group.instance_count);
    if end > instance_count {
        return Err(EncodeError::InvalidInput(format!(
            "group [{}, {end}) exceeds instance_count {instance_count}",
            group.first_instance
        )));
    }
    Ok(())
}

/// Converts a size or offset to the `u32` the wire format uses.
///
/// # Arguments
///
/// * `value` - The size or offset.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the value does not fit in `u32`.
fn to_u32(value: usize) -> Result<u32, EncodeError> {
    u32::try_from(value)
        .map_err(|_| EncodeError::InvalidInput(format!("{value} does not fit in a WTI1 u32 field")))
}

/// Encodes one complete `WTI1` tile.
///
/// Layout: 64-byte header, species table, instances, then draw groups, all little-endian and contiguous.
///
/// # Arguments
///
/// * `tile` - The tile to encode.
///
/// # Returns
///
/// The complete tile bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a field is out of range, a float is not finite, the species or instance
/// list is empty, a list length does not fit its header field, or a draw group is invalid.
pub fn build_wti_tile(tile: &FoliageTile) -> Result<Vec<u8>, EncodeError> {
    if i16::try_from(tile.tile_wx).is_err() {
        return Err(EncodeError::InvalidInput(format!(
            "tile_wx must be in [-32768, 32767], got {}",
            tile.tile_wx
        )));
    }
    if i16::try_from(tile.tile_wy).is_err() {
        return Err(EncodeError::InvalidInput(format!(
            "tile_wy must be in [-32768, 32767], got {}",
            tile.tile_wy
        )));
    }
    if tile.reserved != 0 {
        return Err(EncodeError::InvalidInput(
            "tile.reserved must be zero in WTI1".to_owned(),
        ));
    }
    for value in [tile.center.0, tile.center.1, tile.center.2] {
        check_finite(value, "center")?;
    }
    if tile.species.is_empty() {
        return Err(EncodeError::InvalidInput(
            "tile.species must not be empty".to_owned(),
        ));
    }
    if tile.instances.is_empty() {
        return Err(EncodeError::InvalidInput(
            "tile.instances must not be empty".to_owned(),
        ));
    }
    if tile.species.len() > 0xFFFF || tile.groups.len() > 0xFFFF {
        return Err(EncodeError::InvalidInput(
            "species/group counts must fit in uint16".to_owned(),
        ));
    }
    if u32::try_from(tile.instances.len()).is_err() {
        return Err(EncodeError::InvalidInput(
            "instance count must fit in uint32".to_owned(),
        ));
    }
    for entry in &tile.species {
        validate_species(entry)?;
    }
    for instance in &tile.instances {
        validate_instance(instance)?;
    }
    let instance_count = tile.instances.len() as u64;
    for group in &tile.groups {
        validate_group(group, instance_count)?;
    }

    let species_offset = WTI_HEADER_BYTES;
    let instance_offset = species_offset + tile.species.len() * WTI_SPECIES_BYTES;
    let group_offset = instance_offset + tile.instances.len() * TREE_INSTANCE_BYTES;
    let end = group_offset + tile.groups.len() * WTI_GROUP_BYTES;

    let mut out = Vec::with_capacity(end);
    out.extend_from_slice(&WTI_MAGIC);
    out.extend_from_slice(&WTI_VERSION.to_le_bytes());
    out.extend_from_slice(&(WTI_HEADER_BYTES as u16).to_le_bytes());
    out.extend_from_slice(&(tile.tile_wx as i16).to_le_bytes());
    out.extend_from_slice(&(tile.tile_wy as i16).to_le_bytes());
    out.extend_from_slice(&(tile.species.len() as u16).to_le_bytes());
    out.extend_from_slice(&(tile.groups.len() as u16).to_le_bytes());
    out.extend_from_slice(&(tile.instances.len() as u32).to_le_bytes());
    out.extend_from_slice(&to_u32(species_offset)?.to_le_bytes());
    out.extend_from_slice(&to_u32(instance_offset)?.to_le_bytes());
    out.extend_from_slice(&to_u32(group_offset)?.to_le_bytes());
    out.extend_from_slice(&tile.center.0.to_le_bytes());
    out.extend_from_slice(&tile.center.1.to_le_bytes());
    out.extend_from_slice(&tile.center.2.to_le_bytes());
    out.extend_from_slice(&tile.reserved.to_le_bytes());

    for entry in &tile.species {
        out.extend_from_slice(&entry.species_hash.to_le_bytes());
        out.extend_from_slice(&entry.global_species.to_le_bytes());
        out.extend_from_slice(&entry.page.to_le_bytes());
        out.extend_from_slice(&entry.layer_base.to_le_bytes());
        out.push(entry.views_per_side);
        out.push(entry.tile_size_log2);
        out.extend_from_slice(&entry.flags.to_le_bytes());
    }
    for instance in &tile.instances {
        out.extend_from_slice(&(instance.rtc_x as f32).to_le_bytes());
        out.extend_from_slice(&(instance.rtc_y as f32).to_le_bytes());
        out.extend_from_slice(&(instance.rtc_z as f32).to_le_bytes());
        out.extend_from_slice(&instance.yaw.to_le_bytes());
        out.extend_from_slice(&instance.species.to_le_bytes());
        out.extend_from_slice(&(instance.scale as f32).to_le_bytes());
        out.extend_from_slice(&instance.seed.to_le_bytes());
        out.push(instance.flags);
        out.push(instance.lod_bias as u8);
        out.extend_from_slice(&instance.reserved.to_le_bytes());
    }
    for group in &tile.groups {
        out.extend_from_slice(&group.page.to_le_bytes());
        out.extend_from_slice(&group.first_instance.to_le_bytes());
        out.extend_from_slice(&group.instance_count.to_le_bytes());
        out.extend_from_slice(&group.reserved.to_le_bytes());
    }
    debug_assert_eq!(out.len(), end);
    Ok(out)
}

/// Reads one little-endian value of a fixed width from a byte cursor.
struct Cursor<'a> {
    /// Remaining bytes.
    data: &'a [u8],
    /// Byte offset of the cursor from the start of the file.
    offset: usize,
}

impl<'a> Cursor<'a> {
    /// Creates a cursor over the whole tile.
    ///
    /// # Arguments
    ///
    /// * `data` - The tile bytes.
    ///
    /// # Returns
    ///
    /// The cursor at offset zero.
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    /// Takes the next `N` bytes.
    ///
    /// # Arguments
    ///
    /// * `N` - Number of bytes.
    ///
    /// # Returns
    ///
    /// The bytes.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn take<const N: usize>(&mut self) -> Result<[u8; N], EncodeError> {
        let chunk = self
            .data
            .get(self.offset..self.offset + N)
            .and_then(|slice| slice.first_chunk::<N>())
            .copied()
            .ok_or_else(|| {
                EncodeError::InvalidInput(format!(
                    "WTI1 tile ends at byte {}, expected {N} more at offset {}",
                    self.data.len(),
                    self.offset
                ))
            })?;
        self.offset += N;
        Ok(chunk)
    }

    /// Reads a `u16`.
    ///
    /// # Returns
    ///
    /// The value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn u16(&mut self) -> Result<u16, EncodeError> {
        Ok(u16::from_le_bytes(self.take()?))
    }

    /// Reads a `u32`.
    ///
    /// # Returns
    ///
    /// The value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn u32(&mut self) -> Result<u32, EncodeError> {
        Ok(u32::from_le_bytes(self.take()?))
    }

    /// Reads an `i16`.
    ///
    /// # Returns
    ///
    /// The value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn i16(&mut self) -> Result<i16, EncodeError> {
        Ok(i16::from_le_bytes(self.take()?))
    }

    /// Reads a `u64`.
    ///
    /// # Returns
    ///
    /// The value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn u64(&mut self) -> Result<u64, EncodeError> {
        Ok(u64::from_le_bytes(self.take()?))
    }

    /// Reads one byte.
    ///
    /// # Returns
    ///
    /// The value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn u8(&mut self) -> Result<u8, EncodeError> {
        Ok(self.take::<1>()?[0])
    }

    /// Reads an `f32`.
    ///
    /// # Returns
    ///
    /// The value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn f32(&mut self) -> Result<f32, EncodeError> {
        Ok(f32::from_le_bytes(self.take()?))
    }

    /// Reads an `f64`.
    ///
    /// # Returns
    ///
    /// The value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the tile ends early.
    fn f64(&mut self) -> Result<f64, EncodeError> {
        Ok(f64::from_le_bytes(self.take()?))
    }
}

/// Decodes and validates one complete `WTI1` tile (port of `parse_wti_tile` in `foliage.py`).
///
/// The three offsets must describe the contiguous layout, the tile length must match exactly, and every record is
/// validated with the same rules as the encoder.
///
/// # Arguments
///
/// * `data` - The raw tile bytes.
///
/// # Returns
///
/// The decoded tile.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the magic, version, header size, reserved words, offsets, length or any
/// record are invalid.
pub fn parse_wti_tile(data: &[u8]) -> Result<FoliageTile, EncodeError> {
    if data.len() < WTI_HEADER_BYTES {
        return Err(EncodeError::InvalidInput(format!(
            "WTI1 tile needs at least {WTI_HEADER_BYTES} bytes, got {}",
            data.len()
        )));
    }
    let mut cursor = Cursor::new(data);
    let magic = cursor.take::<4>()?;
    if magic != WTI_MAGIC {
        return Err(EncodeError::InvalidInput(format!(
            "invalid WTI1 magic: {magic:?}"
        )));
    }
    let version = cursor.u16()?;
    if version != WTI_VERSION {
        return Err(EncodeError::InvalidInput(format!(
            "unsupported WTI1 version {version}, expected {WTI_VERSION}"
        )));
    }
    let header_bytes = cursor.u16()?;
    if usize::from(header_bytes) != WTI_HEADER_BYTES {
        return Err(EncodeError::InvalidInput(format!(
            "invalid WTI1 header size {header_bytes}, expected {WTI_HEADER_BYTES}"
        )));
    }
    let tile_wx = i32::from(cursor.i16()?);
    let tile_wy = i32::from(cursor.i16()?);
    let species_count = cursor.u16()?;
    let group_count = cursor.u16()?;
    let instance_count = cursor.u32()?;
    let species_offset = cursor.u32()?;
    let instance_offset = cursor.u32()?;
    let group_offset = cursor.u32()?;
    let center = (cursor.f64()?, cursor.f64()?, cursor.f64()?);
    let reserved = cursor.u64()?;
    if reserved != 0 {
        return Err(EncodeError::InvalidInput(
            "WTI1 header reserved must be zero".to_owned(),
        ));
    }
    if species_count == 0 || instance_count == 0 {
        return Err(EncodeError::InvalidInput(
            "WTI1 tile must contain at least one species and one instance".to_owned(),
        ));
    }
    let expected_species = WTI_HEADER_BYTES;
    let expected_instances = expected_species + usize::from(species_count) * WTI_SPECIES_BYTES;
    let expected_groups = expected_instances + instance_count as usize * TREE_INSTANCE_BYTES;
    if (
        species_offset as usize,
        instance_offset as usize,
        group_offset as usize,
    ) != (expected_species, expected_instances, expected_groups)
    {
        return Err(EncodeError::InvalidInput(format!(
            "WTI1 offsets do not match the contiguous layout: got ({species_offset}, \
             {instance_offset}, {group_offset}), expected ({expected_species}, \
             {expected_instances}, {expected_groups})"
        )));
    }
    let end = expected_groups + usize::from(group_count) * WTI_GROUP_BYTES;
    if data.len() != end {
        return Err(EncodeError::InvalidInput(format!(
            "WTI1 tile length is {}, expected {end}",
            data.len()
        )));
    }

    let mut species = Vec::with_capacity(usize::from(species_count));
    for _ in 0..species_count {
        species.push(TileSpecies {
            species_hash: cursor.u32()?,
            global_species: cursor.u16()?,
            page: cursor.u16()?,
            layer_base: cursor.u32()?,
            views_per_side: cursor.u8()?,
            tile_size_log2: cursor.u8()?,
            flags: cursor.u16()?,
        });
    }
    let mut instances = Vec::with_capacity(instance_count as usize);
    for _ in 0..instance_count {
        instances.push(TreeInstance {
            rtc_x: f64::from(cursor.f32()?),
            rtc_y: f64::from(cursor.f32()?),
            rtc_z: f64::from(cursor.f32()?),
            yaw: cursor.u16()?,
            species: cursor.u16()?,
            scale: f64::from(cursor.f32()?),
            seed: cursor.u16()?,
            flags: cursor.u8()?,
            lod_bias: i8::from_le_bytes(cursor.take::<1>()?),
            reserved: cursor.u32()?,
        });
    }
    let mut groups = Vec::with_capacity(usize::from(group_count));
    for _ in 0..group_count {
        groups.push(TileDrawGroup {
            page: cursor.u16()?,
            first_instance: cursor.u32()?,
            instance_count: cursor.u32()?,
            reserved: cursor.u16()?,
        });
    }
    for entry in &species {
        validate_species(entry)?;
    }
    for instance in &instances {
        validate_instance(instance)?;
    }
    for group in &groups {
        validate_group(group, u64::from(instance_count))?;
    }
    Ok(FoliageTile {
        tile_wx,
        tile_wy,
        center,
        species,
        instances,
        groups,
        reserved,
    })
}
