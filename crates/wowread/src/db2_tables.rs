//! Schemas, typed rows and decode functions of the eight client tables the route data needs.
//!
//! Every table has one [`TableSchema`] constant, one row struct and one `decode_*` function. A decode reads every row;
//! when any row fails an accessor, the result is an error that lists every failure, so no partial table is imported.
//!
//! Column indices are positions in the community definitions for build 1.60.1.x, with the non-inline id column left
//! out. Columns that are not read are declared too, so the field count matches the file.

use std::collections::{BTreeMap, BTreeSet};

use crate::wdc5::{
    FieldSpec, FieldType, Row, TableSchema, Wdc5, Wdc5Error, Wdc5Errors, Wdc5Report,
};

/// `UiMapID` of the multi-continent Azeroth world map, skipped when indexing zone assignments.
pub const WORLD_UIMAP_ID: i64 = 947;

/// Builds a [`FieldSpec`].
///
/// # Arguments
///
/// * `name` - Column name.
/// * `ty` - Declared type.
/// * `len` - Array length; `1` for a scalar.
///
/// # Returns
///
/// The column description.
const fn field(name: &'static str, ty: FieldType, len: u16) -> FieldSpec {
    FieldSpec { name, ty, len }
}

/// Schema of `TaxiNodes`: flight masters and their positions.
pub const TAXI_NODES: TableSchema = TableSchema {
    name: "TaxiNodes",
    file_data_id: 1_068_100,
    layout_hashes: &[0xE7B5_97F0],
    fields: &[
        field("Name_lang", FieldType::String, 1),
        field("Pos", FieldType::F32, 3),
        field("MapOffset", FieldType::F32, 2),
        field("FlightMapOffset", FieldType::F32, 2),
        field("ID", FieldType::InlineId, 1),
        field("ContinentID", FieldType::U32, 1),
        field("ConditionID", FieldType::U32, 1),
        field("CharacterBitNumber", FieldType::U32, 1),
        field("Flags", FieldType::U32, 1),
        field("UiTextureKitID", FieldType::U32, 1),
        field("MinimapAtlasMemberID", FieldType::U32, 1),
        field("Facing", FieldType::F32, 1),
        field("SpecialIconConditionID", FieldType::U32, 1),
        field("VisibilityConditionID", FieldType::U32, 1),
        field("MountCreatureID", FieldType::U32, 2),
    ],
    pallet_column_order_proven: false,
};

/// Schema of `TaxiPath`: one flight edge between two taxi nodes.
pub const TAXI_PATH: TableSchema = TableSchema {
    name: "TaxiPath",
    file_data_id: 1_067_802,
    layout_hashes: &[0xA303_DE51],
    fields: &[
        field("ID", FieldType::InlineId, 1),
        field("FromTaxiNode", FieldType::U32, 1),
        field("ToTaxiNode", FieldType::U32, 1),
        field("Cost", FieldType::U32, 1),
    ],
    pallet_column_order_proven: false,
};

/// Schema of `TaxiPathNode`: the waypoints of a flight edge.
pub const TAXI_PATH_NODE: TableSchema = TableSchema {
    name: "TaxiPathNode",
    file_data_id: 1_000_437,
    layout_hashes: &[0xFE36_2E70],
    fields: &[
        field("Loc", FieldType::F32, 3),
        field("ID", FieldType::InlineId, 1),
        field("PathID", FieldType::U32, 1),
        field("NodeIndex", FieldType::U32, 1),
        field("ContinentID", FieldType::U32, 1),
        field("Flags", FieldType::U32, 1),
        field("Delay", FieldType::U32, 1),
        field("ArrivalEventID", FieldType::U32, 1),
        field("DepartureEventID", FieldType::U32, 1),
    ],
    pallet_column_order_proven: false,
};

/// Schema of `AreaTable`: named areas; ids come from the id list.
pub const AREA_TABLE: TableSchema = TableSchema {
    name: "AreaTable",
    file_data_id: 1_353_545,
    layout_hashes: &[0x9995_B797],
    fields: &[
        field("ZoneName", FieldType::String, 1),
        field("AreaName_lang", FieldType::String, 1),
        field("ContinentID", FieldType::U32, 1),
        field("ParentAreaID", FieldType::U32, 1),
        field("AreaBit", FieldType::U32, 1),
        field("SoundProviderPref", FieldType::U32, 1),
        field("SoundProviderPrefUnderwater", FieldType::U32, 1),
        field("AmbienceID", FieldType::U32, 1),
        field("UwAmbience", FieldType::U32, 1),
        field("ZoneMusic", FieldType::U32, 1),
        field("UwZoneMusic", FieldType::U32, 1),
        field("ExplorationLevel", FieldType::U32, 1),
        field("IntroSound", FieldType::U32, 1),
        field("UwIntroSound", FieldType::U32, 1),
        field("FactionGroupMask", FieldType::U32, 1),
        field("Ambient_multiplier", FieldType::F32, 1),
        field("MountFlags", FieldType::U32, 1),
        field("PvpCombatWorldStateID", FieldType::U32, 1),
        field("WildBattlePetLevelMin", FieldType::U32, 1),
        field("WildBattlePetLevelMax", FieldType::U32, 1),
        field("WindSettingsID", FieldType::U32, 1),
        field("ContentTuningID", FieldType::U32, 1),
        field("Flags", FieldType::U32, 2),
        field("LiquidTypeID", FieldType::U32, 4),
    ],
    pallet_column_order_proven: false,
};

/// Schema of `ContentTuning`: level ranges of content.
pub const CONTENT_TUNING: TableSchema = TableSchema {
    name: "ContentTuning",
    file_data_id: 1_962_930,
    layout_hashes: &[0xA3E1_3004],
    fields: &[
        field("ID", FieldType::InlineId, 1),
        field("Flags", FieldType::U32, 1),
        field("ExpansionID", FieldType::U32, 1),
        field("HPScalingCurveID", FieldType::U32, 1),
        field("DMGScalingCurveID", FieldType::U32, 1),
        field("HPPrimaryStatScalingCurveID", FieldType::U32, 1),
        field("DMGPrimaryStatScalingCurveID", FieldType::U32, 1),
        field(
            "PrimaryStatScalingModPlayerDataElementCharacterID",
            FieldType::U32,
            1,
        ),
        field("PrimaryStatScalingModMultiplier", FieldType::F32, 1),
        field("MinLevelSquish", FieldType::I32, 1),
        field("MaxLevelSquish", FieldType::I32, 1),
        field("MinLevelScalingOffset", FieldType::I32, 1),
        field("MaxLevelScalingOffset", FieldType::I32, 1),
        field("AllowedMinOffset", FieldType::U32, 1),
        field("AllowedMaxOffset", FieldType::U32, 1),
        field("LfgMinLevel", FieldType::U32, 1),
        field("LfgMaxLevel", FieldType::U32, 1),
        field("ILevel", FieldType::U32, 1),
        field("XpMultQuest", FieldType::F32, 1),
    ],
    pallet_column_order_proven: false,
};

/// Schema of `UiMap`: world map pages.
pub const UI_MAP: TableSchema = TableSchema {
    name: "UiMap",
    file_data_id: 1_957_206,
    layout_hashes: &[0xDB51_D55F],
    fields: &[
        field("Name_lang", FieldType::String, 1),
        field("ID", FieldType::InlineId, 1),
        field("ParentUiMapID", FieldType::U32, 1),
        field("Flags", FieldType::U32, 1),
        field("System", FieldType::U32, 1),
        field("Type", FieldType::U32, 1),
        field("BountySetID", FieldType::U32, 1),
        field("BountyDisplayLocation", FieldType::U32, 1),
        field("VisibilityPlayerConditionID", FieldType::U32, 1),
        field("HelpTextPosition", FieldType::U32, 1),
        field("BkgAtlasID", FieldType::U32, 1),
        field("AlternateUiMapGroup", FieldType::U32, 1),
        field("ContentTuningID", FieldType::U32, 1),
        field("AdventureMapTextureKitID", FieldType::U32, 1),
        field("MapArtZoneTextPosition", FieldType::U32, 1),
    ],
    pallet_column_order_proven: false,
};

/// Schema of `UiMapAssignment`: which map and area a world map page covers.
pub const UI_MAP_ASSIGNMENT: TableSchema = TableSchema {
    name: "UiMapAssignment",
    file_data_id: 1_957_219,
    layout_hashes: &[0xC9CC_8DFB],
    fields: &[
        field("UiMin", FieldType::F32, 2),
        field("UiMax", FieldType::F32, 2),
        field("Region", FieldType::F32, 6),
        field("ID", FieldType::InlineId, 1),
        field("UiMapID", FieldType::U32, 1),
        field("OrderIndex", FieldType::I32, 1),
        field("MapID", FieldType::I32, 1),
        field("AreaID", FieldType::I32, 1),
        field("WMODoodadPlacementID", FieldType::U32, 1),
        field("WMOGroupID", FieldType::U32, 1),
        field("Field_11_2_5_62687_010", FieldType::U32, 1),
    ],
    pallet_column_order_proven: false,
};

/// Schema of `LiquidType`: liquid kinds; ids come from the id list.
pub const LIQUID_TYPE: TableSchema = TableSchema {
    name: "LiquidType",
    file_data_id: 1_371_380,
    layout_hashes: &[0xD1EC_EEC9],
    fields: &[
        field("Name", FieldType::String, 1),
        field("Texture", FieldType::String, 6),
        field("Flags", FieldType::U32, 1),
        field("SoundBank", FieldType::U32, 1),
        field("SoundID", FieldType::U32, 1),
        field("SpellID", FieldType::U32, 1),
        field("MaxDarkenDepth", FieldType::F32, 1),
        field("FogDarkenIntensity", FieldType::F32, 1),
        field("AmbDarkenIntensity", FieldType::F32, 1),
        field("DirDarkenIntensity", FieldType::F32, 1),
        field("LightID", FieldType::U32, 1),
        field("ParticleScale", FieldType::F32, 1),
        field("ParticleMovement", FieldType::U32, 1),
        field("ParticleTexSlots", FieldType::U32, 1),
        field("MaterialID", FieldType::U32, 1),
        field("MinimapStaticCol", FieldType::U32, 1),
        field("FrameCountTexture", FieldType::U32, 6),
        field("Color", FieldType::U32, 3),
        field("Float", FieldType::F32, 38),
        field("Int", FieldType::U32, 4),
        field("Coefficient", FieldType::F32, 4),
    ],
    pallet_column_order_proven: true,
};

/// One decoded `TaxiNodes` row.
#[derive(Debug, Clone, PartialEq)]
pub struct TaxiNodeRow {
    /// Row id.
    pub id: u32,
    /// Display name of the node.
    pub name: String,
    /// Map (continent) the node is on.
    pub map_id: u32,
    /// Position of the node in world coordinates.
    pub pos: [f32; 3],
    /// Node flags.
    pub flags: u32,
}

/// One decoded `TaxiPath` row.
#[derive(Debug, Clone, PartialEq)]
pub struct TaxiPathRow {
    /// Row id.
    pub id: u32,
    /// Taxi node the edge starts at.
    pub from_node: u32,
    /// Taxi node the edge ends at.
    pub to_node: u32,
    /// Cost of the flight in copper.
    pub cost: u32,
}

/// One decoded `TaxiPathNode` row.
#[derive(Debug, Clone, PartialEq)]
pub struct TaxiPathNodeRow {
    /// Row id.
    pub id: u32,
    /// `TaxiPath` the waypoint belongs to.
    pub path_id: u32,
    /// Position of the waypoint along its path.
    pub node_index: u32,
    /// Map (continent) the waypoint is on.
    pub map_id: u32,
    /// Position of the waypoint in world coordinates.
    pub loc: [f32; 3],
    /// Waypoint flags.
    pub flags: u32,
    /// Delay at the waypoint in milliseconds.
    pub delay: u32,
}

/// One decoded `AreaTable` row.
#[derive(Debug, Clone, PartialEq)]
pub struct AreaTableRow {
    /// Row id.
    pub id: u32,
    /// Display name of the area.
    pub name: String,
    /// Map (continent) the area is on.
    pub map_id: u32,
    /// Parent area id, `0` for a zone.
    pub parent_id: u32,
    /// Exploration level.
    pub exploration_level: u32,
    /// Faction group mask.
    pub faction_group_mask: u32,
    /// Content tuning id.
    pub content_tuning_id: u32,
    /// The two area flag words.
    pub flags: [u32; 2],
}

/// One decoded `ContentTuning` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ContentTuningRow {
    /// Row id.
    pub id: u32,
    /// Content tuning flags.
    pub flags: u32,
    /// Minimum level after squish.
    pub min_level_squish: i32,
    /// Maximum level after squish.
    pub max_level_squish: i32,
    /// Minimum scaling level offset.
    pub min_level_scaling_offset: i32,
    /// Maximum scaling level offset.
    pub max_level_scaling_offset: i32,
}

/// One decoded `UiMap` row.
#[derive(Debug, Clone, PartialEq)]
pub struct UiMapRow {
    /// Row id.
    pub id: u32,
    /// Content tuning id of the map page.
    pub content_tuning_id: u32,
}

/// One decoded `UiMapAssignment` row.
#[derive(Debug, Clone, PartialEq)]
pub struct UiMapAssignmentRow {
    /// Row id.
    pub id: u32,
    /// `UiMap` the assignment belongs to.
    pub ui_map_id: u32,
    /// Order of the assignment among those of the same map page.
    pub order_index: i32,
    /// Map the page covers.
    pub map_id: i32,
    /// Area the page covers, `0` for none.
    pub area_id: i32,
    /// Normalized minimum `(x, y)` rectangle in UI space.
    pub ui_min: [f32; 2],
    /// Normalized maximum `(x, y)` rectangle in UI space.
    pub ui_max: [f32; 2],
    /// World bounding box `(min_x, min_y, min_z, max_x, max_y, max_z)` in yards.
    pub region: [f32; 6],
}

impl UiMapAssignmentRow {
    /// Converts `QuestieDB` zone percentages to `WoW` world yards.
    ///
    /// `x_pct` grows west to east (`max_y` to `min_y`) and `y_pct` grows north to south (`max_x` to `min_x`).
    ///
    /// # Arguments
    ///
    /// * `x_pct` - Horizontal percentage in `0..=100`.
    /// * `y_pct` - Vertical percentage in `0..=100`.
    ///
    /// # Returns
    ///
    /// `(wow_x, wow_y)` in yards.
    #[must_use]
    pub fn pct_to_wow_coords(&self, x_pct: f64, y_pct: f64) -> (f64, f64) {
        let min_x = f64::from(self.region[0]);
        let min_y = f64::from(self.region[1]);
        let max_x = f64::from(self.region[3]);
        let max_y = f64::from(self.region[4]);
        let wow_x = max_x - (y_pct / 100.0) * (max_x - min_x);
        let wow_y = max_y - (x_pct / 100.0) * (max_y - min_y);
        (wow_x, wow_y)
    }
}

/// Indexes full-frame zone assignments by `UiMapID`, keeping the first valid row per page.
///
/// Skips the Azeroth world map ([`WORLD_UIMAP_ID`]), sub-rectangle overlays, degenerate regions and maps outside
/// `allowed_map_ids`.
///
/// # Arguments
///
/// * `rows` - Parsed `UiMapAssignment` rows.
/// * `allowed_map_ids` - Continent map ids to keep; `None` keeps every map.
///
/// # Returns
///
/// Mapping from `UiMapID` to the first matching [`UiMapAssignmentRow`].
#[must_use]
pub fn index_zone_assignments(
    rows: &[UiMapAssignmentRow],
    allowed_map_ids: Option<&BTreeSet<i64>>,
) -> BTreeMap<i64, UiMapAssignmentRow> {
    let mut indexed = BTreeMap::new();
    for row in rows {
        let ui_map_id = i64::from(row.ui_map_id);
        let map_id = i64::from(row.map_id);
        if ui_map_id == WORLD_UIMAP_ID {
            continue;
        }
        if allowed_map_ids.is_some_and(|allowed| !allowed.contains(&map_id)) {
            continue;
        }
        #[allow(
            clippy::float_cmp,
            reason = "full-frame UI bounds are exact 0.0 and 1.0 constants"
        )]
        let is_full_frame = row.ui_min == [0.0, 0.0] && row.ui_max == [1.0, 1.0];
        if !is_full_frame {
            continue;
        }
        let has_positive_extent = row.region[3] > row.region[0] && row.region[4] > row.region[1];
        if !has_positive_extent {
            continue;
        }
        indexed.entry(ui_map_id).or_insert_with(|| row.clone());
    }
    indexed
}

/// One decoded `LiquidType` row.
#[derive(Debug, Clone, PartialEq)]
pub struct LiquidTypeRow {
    /// Row id.
    pub id: u32,
    /// Sound bank (`0` water, `1` ocean, `2` magma, `3` slime).
    pub sound_bank: u32,
    /// Material id of the liquid.
    pub material_id: u32,
    /// Liquid flags.
    pub flags: u32,
    /// Spell cast on contact, `0` for none.
    pub spell_id: u32,
}

/// Rows of a decoded table and what the parse found.
#[derive(Debug, Clone, PartialEq)]
pub struct Decoded<T> {
    /// The rows in file order: clear sections first, then copy-table rows.
    pub rows: Vec<T>,
    /// Row counts and skipped encrypted sections.
    pub report: Wdc5Report,
}

/// Collects accessor failures so a row never stops at its first one.
#[derive(Debug, Default)]
struct ErrorSink {
    errors: Vec<Wdc5Error>,
}

impl ErrorSink {
    /// Unwraps a value, or records the failure and returns the default.
    ///
    /// # Arguments
    ///
    /// * `result` - Outcome of one accessor.
    ///
    /// # Returns
    ///
    /// The value on success, the type's default after a failure.
    fn take<T: Default>(&mut self, result: Result<T, Wdc5Error>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => {
                self.errors.push(error);
                T::default()
            }
        }
    }

    /// Reads three consecutive elements of a float column.
    ///
    /// # Arguments
    ///
    /// * `row` - The row to read.
    /// * `field` - Column index.
    ///
    /// # Returns
    ///
    /// The three values, `0.0` for any that failed.
    fn vec3(&mut self, row: &Row<'_, '_>, field: usize) -> [f32; 3] {
        [
            self.take(row.f32(field, 0)),
            self.take(row.f32(field, 1)),
            self.take(row.f32(field, 2)),
        ]
    }

    /// Reads a string column into an owned string.
    ///
    /// # Arguments
    ///
    /// * `row` - The row to read.
    /// * `field` - Column index.
    ///
    /// # Returns
    ///
    /// The string, empty after a failure.
    fn string(&mut self, row: &Row<'_, '_>, field: usize) -> String {
        self.take(row.str(field, 0).map(str::to_owned))
    }
}

/// Parses a table and builds one typed row per row of the file.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
/// * `schema` - The expected layout.
/// * `build` - Builds one typed row; records accessor failures in the sink.
///
/// # Returns
///
/// The rows and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] holding the parse error, or every accessor failure of every row.
fn decode_table<T>(
    bytes: &[u8],
    schema: &'static TableSchema,
    build: impl Fn(&Row<'_, '_>, &mut ErrorSink) -> T,
) -> Result<Decoded<T>, Wdc5Errors> {
    let table = Wdc5::parse(bytes, schema).map_err(|error| Wdc5Errors {
        table: schema.name,
        errors: vec![error],
    })?;
    let mut sink = ErrorSink::default();
    let rows: Vec<T> = table.rows().map(|row| build(&row, &mut sink)).collect();
    if sink.errors.is_empty() {
        Ok(Decoded {
            rows,
            report: table.report(),
        })
    } else {
        Err(Wdc5Errors {
            table: schema.name,
            errors: sink.errors,
        })
    }
}

/// Decodes `TaxiNodes`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_taxi_nodes(bytes: &[u8]) -> Result<Decoded<TaxiNodeRow>, Wdc5Errors> {
    decode_table(bytes, &TAXI_NODES, |row, sink| TaxiNodeRow {
        id: row.id(),
        name: sink.string(row, 0),
        map_id: sink.take(row.u32(5, 0)),
        pos: sink.vec3(row, 1),
        flags: sink.take(row.u32(8, 0)),
    })
}

/// Decodes `TaxiPath`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_taxi_paths(bytes: &[u8]) -> Result<Decoded<TaxiPathRow>, Wdc5Errors> {
    decode_table(bytes, &TAXI_PATH, |row, sink| TaxiPathRow {
        id: row.id(),
        from_node: sink.take(row.u32(1, 0)),
        to_node: sink.take(row.u32(2, 0)),
        cost: sink.take(row.u32(3, 0)),
    })
}

/// Decodes `TaxiPathNode`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_taxi_path_nodes(bytes: &[u8]) -> Result<Decoded<TaxiPathNodeRow>, Wdc5Errors> {
    decode_table(bytes, &TAXI_PATH_NODE, |row, sink| TaxiPathNodeRow {
        id: row.id(),
        path_id: sink.take(row.u32(2, 0)),
        node_index: sink.take(row.u32(3, 0)),
        map_id: sink.take(row.u32(4, 0)),
        loc: sink.vec3(row, 0),
        flags: sink.take(row.u32(5, 0)),
        delay: sink.take(row.u32(6, 0)),
    })
}

/// Decodes `AreaTable`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_area_table(bytes: &[u8]) -> Result<Decoded<AreaTableRow>, Wdc5Errors> {
    decode_table(bytes, &AREA_TABLE, |row, sink| AreaTableRow {
        id: row.id(),
        name: sink.string(row, 1),
        map_id: sink.take(row.u32(2, 0)),
        parent_id: sink.take(row.u32(3, 0)),
        exploration_level: sink.take(row.u32(11, 0)),
        faction_group_mask: sink.take(row.u32(14, 0)),
        content_tuning_id: sink.take(row.u32(21, 0)),
        flags: [sink.take(row.u32(22, 0)), sink.take(row.u32(22, 1))],
    })
}

/// Decodes `ContentTuning`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_content_tuning(bytes: &[u8]) -> Result<Decoded<ContentTuningRow>, Wdc5Errors> {
    decode_table(bytes, &CONTENT_TUNING, |row, sink| ContentTuningRow {
        id: row.id(),
        flags: sink.take(row.u32(1, 0)),
        min_level_squish: sink.take(row.i32(9, 0)),
        max_level_squish: sink.take(row.i32(10, 0)),
        min_level_scaling_offset: sink.take(row.i32(11, 0)),
        max_level_scaling_offset: sink.take(row.i32(12, 0)),
    })
}

/// Decodes `UiMap`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_ui_maps(bytes: &[u8]) -> Result<Decoded<UiMapRow>, Wdc5Errors> {
    decode_table(bytes, &UI_MAP, |row, sink| UiMapRow {
        id: row.id(),
        content_tuning_id: sink.take(row.u32(12, 0)),
    })
}

/// Decodes `UiMapAssignment`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_ui_map_assignments(bytes: &[u8]) -> Result<Decoded<UiMapAssignmentRow>, Wdc5Errors> {
    decode_table(bytes, &UI_MAP_ASSIGNMENT, |row, sink| UiMapAssignmentRow {
        id: row.id(),
        ui_map_id: sink.take(row.u32(4, 0)),
        order_index: sink.take(row.i32(5, 0)),
        map_id: sink.take(row.i32(6, 0)),
        area_id: sink.take(row.i32(7, 0)),
        ui_min: [sink.take(row.f32(0, 0)), sink.take(row.f32(0, 1))],
        ui_max: [sink.take(row.f32(1, 0)), sink.take(row.f32(1, 1))],
        region: [
            sink.take(row.f32(2, 0)),
            sink.take(row.f32(2, 1)),
            sink.take(row.f32(2, 2)),
            sink.take(row.f32(2, 3)),
            sink.take(row.f32(2, 4)),
            sink.take(row.f32(2, 5)),
        ],
    })
}

/// Decodes `LiquidType`.
///
/// # Arguments
///
/// * `bytes` - The decoded bytes of the table.
///
/// # Returns
///
/// The rows in file order and the report.
///
/// # Errors
///
/// Returns [`Wdc5Errors`] when the container does not parse or any row fails to decode.
pub fn decode_liquid_types(bytes: &[u8]) -> Result<Decoded<LiquidTypeRow>, Wdc5Errors> {
    decode_table(bytes, &LIQUID_TYPE, |row, sink| LiquidTypeRow {
        id: row.id(),
        sound_bank: sink.take(row.u32(3, 0)),
        material_id: sink.take(row.u32(14, 0)),
        flags: sink.take(row.u32(2, 0)),
        spell_id: sink.take(row.u32(5, 0)),
    })
}
#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use super::{
        AREA_TABLE, AreaTableRow, CONTENT_TUNING, ContentTuningRow, Decoded, LIQUID_TYPE,
        LiquidTypeRow, TAXI_NODES, TAXI_PATH, TAXI_PATH_NODE, TaxiNodeRow, TaxiPathNodeRow,
        TaxiPathRow, UI_MAP, UI_MAP_ASSIGNMENT, UiMapAssignmentRow, UiMapRow, decode_area_table,
        decode_content_tuning, decode_liquid_types, decode_taxi_nodes, decode_taxi_path_nodes,
        decode_taxi_paths, decode_ui_map_assignments, decode_ui_maps,
    };
    use crate::error::WowReadError;
    use crate::test_fixtures::assert_never_panics;
    use crate::wdc5::test_support::{ColKind, RowSpec, Val, Wdc5Builder, n, s};
    use crate::wdc5::{FieldType, TableSchema, Wdc5Error, Wdc5Errors};

    fn builder_for(schema: &'static TableSchema, id_list: bool) -> Wdc5Builder {
        let mut builder = Wdc5Builder::new(schema.layout_hashes[0]);
        if id_list {
            builder = builder.with_id_list();
        }
        for (index, field) in schema.fields.iter().enumerate() {
            builder = builder.column(ColKind::Plain { bits: 32 }, usize::from(field.len));
            if field.ty == FieldType::InlineId {
                builder = builder.inline_id(index);
            }
        }
        builder
    }

    fn blank_row(schema: &'static TableSchema, id: u32) -> RowSpec {
        let cells = schema
            .fields
            .iter()
            .map(|field| {
                let empty = if field.ty == FieldType::String {
                    s("")
                } else {
                    n(0)
                };
                vec![empty; usize::from(field.len)]
            })
            .collect();
        RowSpec { id, cells }
    }

    fn set(mut row: RowSpec, field: usize, elem: usize, value: Val) -> RowSpec {
        row.cells[field][elem] = value;
        row
    }

    fn float(value: f32) -> Val {
        n(value.to_bits())
    }

    fn signed(value: i32) -> Val {
        n(value.cast_unsigned())
    }

    fn taxi_nodes_builder() -> Wdc5Builder {
        builder_for(&TAXI_NODES, false)
            .with_kind(
                5,
                ColKind::Immediate {
                    bits: 16,
                    signed: false,
                },
            )
            .with_kind(8, ColKind::Pallet { index_bits: 2 })
            // Facing is declared a float and stored in 16 bits on the local client; it is never read.
            .with_kind(
                11,
                ColKind::Immediate {
                    bits: 16,
                    signed: false,
                },
            )
    }

    fn taxi_node_row(id: u32, name: Val, map_id: u32, pos: [f32; 3], flags: u32) -> RowSpec {
        let mut row = blank_row(&TAXI_NODES, id);
        row = set(row, 0, 0, name);
        for (elem, value) in pos.iter().enumerate() {
            row = set(row, 1, elem, float(*value));
        }
        row = set(row, 5, 0, n(map_id));
        row = set(row, 8, 0, n(flags));
        set(row, 11, 0, n(0x3C00))
    }

    fn taxi_nodes_bytes() -> Vec<u8> {
        taxi_nodes_builder()
            .clear_section(vec![
                taxi_node_row(7, s("Test Landing"), 1, [1.5, -2.5, 3.25], 3),
                taxi_node_row(8, s("Sample Roost"), 530, [100.0, 200.5, -4.0], 1),
            ])
            .build()
    }

    fn taxi_paths_bytes() -> Vec<u8> {
        let row = |id: u32, from: u32, to: u32, cost: u32| {
            let mut row = blank_row(&TAXI_PATH, id);
            row = set(row, 1, 0, n(from));
            row = set(row, 2, 0, n(to));
            set(row, 3, 0, n(cost))
        };
        builder_for(&TAXI_PATH, false)
            .with_kind(3, ColKind::Common { default: 0 })
            .clear_section(vec![row(1, 2, 3, 150), row(2, 3, 2, 0)])
            .build()
    }

    fn taxi_path_nodes_bytes() -> Vec<u8> {
        let row = |id: u32, path: u32, index: u32, loc: [f32; 3]| {
            let mut row = blank_row(&TAXI_PATH_NODE, id);
            for (elem, value) in loc.iter().enumerate() {
                row = set(row, 0, elem, float(*value));
            }
            row = set(row, 2, 0, n(path));
            row = set(row, 3, 0, n(index));
            row = set(row, 4, 0, n(1));
            row = set(row, 5, 0, n(2));
            set(row, 6, 0, n(250))
        };
        builder_for(&TAXI_PATH_NODE, false)
            .with_kind(
                4,
                ColKind::Immediate {
                    bits: 16,
                    signed: false,
                },
            )
            .clear_section(vec![
                row(10, 1, 0, [1.0, 2.0, 3.0]),
                row(11, 1, 1, [4.0, 5.0, 6.0]),
            ])
            .build()
    }

    fn area_row(id: u32, name: Val, tuning: u32) -> RowSpec {
        let mut row = blank_row(&AREA_TABLE, id);
        row = set(row, 1, 0, name);
        row = set(row, 2, 0, n(530));
        row = set(row, 3, 0, n(9));
        row = set(row, 11, 0, n(12));
        row = set(row, 14, 0, n(3));
        row = set(row, 21, 0, n(tuning));
        row = set(row, 22, 0, n(0x10));
        set(row, 22, 1, n(0x20))
    }

    fn area_table_bytes() -> Vec<u8> {
        builder_for(&AREA_TABLE, true)
            .with_kind(
                2,
                ColKind::Immediate {
                    bits: 16,
                    signed: false,
                },
            )
            .with_kind(11, ColKind::Plain { bits: 8 })
            .with_kind(21, ColKind::Pallet { index_bits: 2 })
            .clear_section_with(
                vec![
                    area_row(100, s("Test Vale"), 5),
                    area_row(101, s("Sample Glen"), 6),
                ],
                vec![(102, 100)],
                0,
            )
            .encrypted_section(0xAB, vec![900, 901])
            .build()
    }

    fn content_tuning_bytes() -> Vec<u8> {
        let row = |id: u32, flags: u32, values: [i32; 4]| {
            let mut row = blank_row(&CONTENT_TUNING, id);
            row = set(row, 1, 0, n(flags));
            for (elem, value) in values.iter().enumerate() {
                row = set(row, 9 + elem, 0, signed(*value));
            }
            row
        };
        builder_for(&CONTENT_TUNING, false)
            .with_kind(
                9,
                ColKind::Immediate {
                    bits: 8,
                    signed: true,
                },
            )
            .with_kind(10, ColKind::SignedImmediate { bits: 16 })
            .with_kind(12, ColKind::Pallet { index_bits: 2 })
            .clear_section(vec![
                row(1, 4, [-1, 60, -20, 70]),
                row(2, 0, [10, -32, 0, -70]),
            ])
            .build()
    }

    fn ui_maps_bytes() -> Vec<u8> {
        let row = |id: u32, tuning: u32| set(blank_row(&UI_MAP, id), 12, 0, n(tuning));
        builder_for(&UI_MAP, false)
            .with_kind(12, ColKind::Common { default: 0 })
            .clear_section(vec![row(947, 0), row(1415, 33)])
            .build()
    }

    fn ui_map_assignments_bytes() -> Vec<u8> {
        let row = |id: u32, ui_map: u32, order: i32, map: i32, area: i32, seed: f32| {
            let mut row = blank_row(&UI_MAP_ASSIGNMENT, id);
            row = set(row, 0, 0, n((0.1 + seed).to_bits()));
            row = set(row, 0, 1, n((0.2 + seed).to_bits()));
            row = set(row, 1, 0, n((0.8 + seed).to_bits()));
            row = set(row, 1, 1, n((0.9 + seed).to_bits()));
            row = set(row, 2, 0, n((1.0 + seed).to_bits()));
            row = set(row, 2, 1, n((2.0 + seed).to_bits()));
            row = set(row, 2, 2, n((3.0 + seed).to_bits()));
            row = set(row, 2, 3, n((4.0 + seed).to_bits()));
            row = set(row, 2, 4, n((5.0 + seed).to_bits()));
            row = set(row, 2, 5, n((6.0 + seed).to_bits()));
            row = set(row, 4, 0, n(ui_map));
            row = set(row, 5, 0, signed(order));
            row = set(row, 6, 0, signed(map));
            set(row, 7, 0, signed(area))
        };
        builder_for(&UI_MAP_ASSIGNMENT, false)
            .with_kind(
                5,
                ColKind::Immediate {
                    bits: 8,
                    signed: true,
                },
            )
            .with_kind(6, ColKind::Pallet { index_bits: 2 })
            .clear_section(vec![
                row(1, 947, -1, -1, 0, 0.0),
                row(2, 1415, 3, 0, 1519, 10.0),
            ])
            .build()
    }

    fn liquid_row(id: u32, bank: u32, material: u32, flags: u32, spell: u32) -> RowSpec {
        let mut row = blank_row(&LIQUID_TYPE, id);
        row = set(row, 0, 0, s("Test Liquid"));
        row = set(row, 2, 0, n(flags));
        row = set(row, 3, 0, n(bank));
        row = set(row, 4, 0, n(77));
        row = set(row, 5, 0, n(spell));
        row = set(row, 14, 0, n(material));
        set(row, 17, 0, n(0x00FF_00FF))
    }

    fn liquid_types_bytes() -> Vec<u8> {
        builder_for(&LIQUID_TYPE, true)
            .with_kind(
                2,
                ColKind::Immediate {
                    bits: 16,
                    signed: true,
                },
            )
            .with_kind(
                3,
                ColKind::Immediate {
                    bits: 8,
                    signed: false,
                },
            )
            // A pallet-array column before a pallet column: LiquidType proves the column order.
            .with_kind(
                4,
                ColKind::PalletArray {
                    index_bits: 2,
                    cardinality: 1,
                },
            )
            .with_kind(5, ColKind::Pallet { index_bits: 2 })
            .with_kind(14, ColKind::Common { default: 4 })
            .clear_section(vec![
                liquid_row(1, 0, 4, 0x20, 0),
                liquid_row(5, 2, 9, 0x8, 1234),
            ])
            .build()
    }

    #[test]
    fn w8_taxi_nodes_decode_with_an_unread_column_stored_narrower_than_declared() {
        let decoded = decode_taxi_nodes(&taxi_nodes_bytes()).unwrap();
        assert_eq!(
            decoded.rows,
            vec![
                TaxiNodeRow {
                    id: 7,
                    name: "Test Landing".to_owned(),
                    map_id: 1,
                    pos: [1.5, -2.5, 3.25],
                    flags: 3
                },
                TaxiNodeRow {
                    id: 8,
                    name: "Sample Roost".to_owned(),
                    map_id: 530,
                    pos: [100.0, 200.5, -4.0],
                    flags: 1
                },
            ]
        );
        assert_eq!(decoded.report.table, "TaxiNodes");
        assert_eq!(decoded.report.header_rows, 2);
        assert_eq!(decoded.report.layout_hash, 0xE7B5_97F0);
    }

    #[test]
    fn w8_taxi_paths_decode() {
        let decoded = decode_taxi_paths(&taxi_paths_bytes()).unwrap();
        assert_eq!(
            decoded.rows,
            vec![
                TaxiPathRow {
                    id: 1,
                    from_node: 2,
                    to_node: 3,
                    cost: 150
                },
                TaxiPathRow {
                    id: 2,
                    from_node: 3,
                    to_node: 2,
                    cost: 0
                },
            ]
        );
    }

    #[test]
    fn w8_taxi_path_nodes_decode() {
        let decoded = decode_taxi_path_nodes(&taxi_path_nodes_bytes()).unwrap();
        assert_eq!(
            decoded.rows,
            vec![
                TaxiPathNodeRow {
                    id: 10,
                    path_id: 1,
                    node_index: 0,
                    map_id: 1,
                    loc: [1.0, 2.0, 3.0],
                    flags: 2,
                    delay: 250
                },
                TaxiPathNodeRow {
                    id: 11,
                    path_id: 1,
                    node_index: 1,
                    map_id: 1,
                    loc: [4.0, 5.0, 6.0],
                    flags: 2,
                    delay: 250
                },
            ]
        );
    }

    #[test]
    fn w8_area_table_decodes_with_ids_a_copy_row_and_a_skipped_encrypted_section() {
        let decoded = decode_area_table(&area_table_bytes()).unwrap();
        let expected = |id: u32, name: &str, tuning: u32| AreaTableRow {
            id,
            name: name.to_owned(),
            map_id: 530,
            parent_id: 9,
            exploration_level: 12,
            faction_group_mask: 3,
            content_tuning_id: tuning,
            flags: [0x10, 0x20],
        };
        assert_eq!(
            decoded.rows,
            vec![
                expected(100, "Test Vale", 5),
                expected(101, "Sample Glen", 6),
                expected(102, "Test Vale", 5),
            ]
        );
        assert_eq!(decoded.report.copied_rows, 1);
        assert_eq!(decoded.report.skipped_encrypted_rows, 2);
        assert_eq!(decoded.report.skipped_encrypted_ids, vec![900, 901]);
    }

    #[test]
    fn w8_content_tuning_decodes_signed_values_at_their_stored_widths() {
        let decoded = decode_content_tuning(&content_tuning_bytes()).unwrap();
        assert_eq!(
            decoded.rows,
            vec![
                ContentTuningRow {
                    id: 1,
                    flags: 4,
                    min_level_squish: -1,
                    max_level_squish: 60,
                    min_level_scaling_offset: -20,
                    max_level_scaling_offset: 70
                },
                ContentTuningRow {
                    id: 2,
                    flags: 0,
                    min_level_squish: 10,
                    max_level_squish: -32,
                    min_level_scaling_offset: 0,
                    max_level_scaling_offset: -70
                },
            ]
        );
    }

    #[test]
    fn w8_ui_maps_decode_a_common_value_and_its_default() {
        let decoded = decode_ui_maps(&ui_maps_bytes()).unwrap();
        assert_eq!(
            decoded.rows,
            vec![
                UiMapRow {
                    id: 947,
                    content_tuning_id: 0
                },
                UiMapRow {
                    id: 1415,
                    content_tuning_id: 33
                },
            ]
        );
    }

    #[test]
    fn w8_ui_map_assignments_decode_negative_ids() {
        let decoded = decode_ui_map_assignments(&ui_map_assignments_bytes()).unwrap();
        assert_eq!(
            decoded.rows,
            vec![
                UiMapAssignmentRow {
                    id: 1,
                    ui_map_id: 947,
                    order_index: -1,
                    map_id: -1,
                    area_id: 0,
                    ui_min: [0.1, 0.2],
                    ui_max: [0.8, 0.9],
                    region: [1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
                },
                UiMapAssignmentRow {
                    id: 2,
                    ui_map_id: 1415,
                    order_index: 3,
                    map_id: 0,
                    area_id: 1519,
                    ui_min: [10.1, 10.2],
                    ui_max: [10.8, 10.9],
                    region: [11.0, 12.0, 13.0, 14.0, 15.0, 16.0],
                },
            ]
        );
    }

    #[test]
    fn ui_map_assignment_pct_to_wow_and_index_filter_work() {
        let row = UiMapAssignmentRow {
            id: 1,
            ui_map_id: 1429,
            order_index: 0,
            map_id: 0,
            area_id: 12,
            ui_min: [0.0, 0.0],
            ui_max: [1.0, 1.0],
            region: [0.0, 0.0, 0.0, 100.0, 200.0, 0.0],
        };
        assert_eq!(row.pct_to_wow_coords(0.0, 0.0), (100.0, 200.0));
        assert_eq!(row.pct_to_wow_coords(100.0, 100.0), (0.0, 0.0));
        // Asymmetric inputs catch x_pct/y_pct or min/max axis swaps.
        assert_eq!(row.pct_to_wow_coords(25.0, 75.0), (25.0, 150.0));

        let world_row = UiMapAssignmentRow {
            id: 2,
            ui_map_id: 947,
            ..row.clone()
        };
        let sub_rect = UiMapAssignmentRow {
            id: 3,
            ui_map_id: 1430,
            ui_min: [0.1, 0.0],
            ..row.clone()
        };
        let other_map = UiMapAssignmentRow {
            id: 4,
            ui_map_id: 1431,
            map_id: 1,
            ..row.clone()
        };
        let inverted_region = UiMapAssignmentRow {
            id: 5,
            ui_map_id: 1432,
            region: [100.0, 0.0, 0.0, 0.0, 200.0, 0.0],
            ..row.clone()
        };
        let duplicate_later = UiMapAssignmentRow {
            id: 6,
            order_index: 1,
            ..row.clone()
        };
        let allowed = std::collections::BTreeSet::from([0_i64]);
        let indexed = super::index_zone_assignments(
            &[
                world_row,
                sub_rect,
                other_map,
                inverted_region,
                row,
                duplicate_later,
            ],
            Some(&allowed),
        );
        assert_eq!(indexed.len(), 1);
        assert_eq!(indexed.get(&1429).unwrap().id, 1);
    }

    #[test]
    fn w8_liquid_types_equal_the_written_values_with_a_proven_pallet_order() {
        let decoded = decode_liquid_types(&liquid_types_bytes()).unwrap();
        assert_eq!(
            decoded.rows,
            vec![
                LiquidTypeRow {
                    id: 1,
                    sound_bank: 0,
                    material_id: 4,
                    flags: 0x20,
                    spell_id: 0
                },
                LiquidTypeRow {
                    id: 5,
                    sound_bank: 2,
                    material_id: 9,
                    flags: 0x8,
                    spell_id: 1234
                },
            ]
        );
    }

    #[test]
    fn w9_three_bad_string_offsets_report_three_bad_strings() {
        let bad = |id: u32| taxi_node_row(id, n(0x00FF_0000), 1, [0.0; 3], 3);
        let bytes = taxi_nodes_builder()
            .clear_section(vec![
                bad(1),
                taxi_node_row(2, s("Fine"), 1, [0.0; 3], 3),
                bad(3),
                bad(4),
            ])
            .build();
        let errors = decode_taxi_nodes(&bytes).unwrap_err();
        assert_eq!(errors.table, "TaxiNodes");
        assert_eq!(errors.errors.len(), 3);
        let ids: Vec<u32> = errors
            .errors
            .iter()
            .map(|error| match error {
                Wdc5Error::BadString { id, field: 0, .. } => *id,
                other => panic!("expected a bad string, got {other:?}"),
            })
            .collect();
        assert_eq!(ids, vec![1, 3, 4]);
        assert_eq!(errors.to_string(), "TaxiNodes: 3 decode problem(s)");
    }

    #[test]
    fn w9_a_file_that_does_not_parse_gives_one_error_and_no_rows() {
        let mut bytes = taxi_paths_bytes();
        bytes[0] = b'X';
        let errors = decode_taxi_paths(&bytes).unwrap_err();
        assert_eq!(errors.table, "TaxiPath");
        assert_eq!(errors.errors, vec![Wdc5Error::BadMagic { found: *b"XDC5" }]);
        let mismatch = decode_taxi_nodes(&taxi_paths_bytes()).unwrap_err();
        assert!(matches!(
            mismatch.errors.as_slice(),
            [Wdc5Error::LayoutMismatch {
                table: "TaxiNodes",
                found: 0xA303_DE51
            }]
        ));
    }

    #[test]
    fn a_table_error_converts_into_the_crate_error() {
        let errors = decode_ui_maps(&[]).unwrap_err();
        let converted = WowReadError::from(errors.clone());
        assert!(matches!(&converted, WowReadError::Table(inner) if *inner == errors));
        assert_eq!(
            converted.to_string(),
            "table error: UiMap: 1 decode problem(s)"
        );
    }

    #[test]
    fn every_schema_declares_its_identity_and_only_liquid_type_proves_the_order() {
        let documented: [(&TableSchema, u32, u32, usize, bool); 8] = [
            (&TAXI_NODES, 1_068_100, 0xE7B5_97F0, 15, false),
            (&TAXI_PATH, 1_067_802, 0xA303_DE51, 4, false),
            (&TAXI_PATH_NODE, 1_000_437, 0xFE36_2E70, 9, false),
            (&AREA_TABLE, 1_353_545, 0x9995_B797, 24, false),
            (&CONTENT_TUNING, 1_962_930, 0xA3E1_3004, 19, false),
            (&UI_MAP, 1_957_206, 0xDB51_D55F, 15, false),
            (&UI_MAP_ASSIGNMENT, 1_957_219, 0xC9CC_8DFB, 11, false),
            (&LIQUID_TYPE, 1_371_380, 0xD1EC_EEC9, 21, true),
        ];
        for (schema, file_data_id, layout_hash, columns, proven) in documented {
            assert_eq!(schema.file_data_id, file_data_id, "{}", schema.name);
            assert_eq!(schema.layout_hashes, &[layout_hash], "{}", schema.name);
            assert_eq!(schema.fields.len(), columns, "{}", schema.name);
            assert_eq!(schema.pallet_column_order_proven, proven, "{}", schema.name);
        }
    }

    #[test]
    fn rows_and_decoded_tables_are_debug_clone_and_partial_eq() {
        fn assert_traits<T: Debug + Clone + PartialEq>() {}
        assert_traits::<TaxiNodeRow>();
        assert_traits::<TaxiPathRow>();
        assert_traits::<TaxiPathNodeRow>();
        assert_traits::<AreaTableRow>();
        assert_traits::<ContentTuningRow>();
        assert_traits::<UiMapRow>();
        assert_traits::<UiMapAssignmentRow>();
        assert_traits::<LiquidTypeRow>();
        assert_traits::<Decoded<LiquidTypeRow>>();
        assert_traits::<Wdc5Errors>();
    }

    #[test]
    fn w10_every_decode_never_panics_on_mutated_files() {
        fn fuzz<T>(name: &str, valid: &[u8], decode: fn(&[u8]) -> Result<Decoded<T>, Wdc5Errors>) {
            assert!(decode(valid).is_ok(), "{name} fixture is valid");
            assert_never_panics(name, 20_240_602, 10_000, valid, decode);
        }
        fuzz("decode_taxi_nodes", &taxi_nodes_bytes(), decode_taxi_nodes);
        fuzz("decode_taxi_paths", &taxi_paths_bytes(), decode_taxi_paths);
        fuzz(
            "decode_taxi_path_nodes",
            &taxi_path_nodes_bytes(),
            decode_taxi_path_nodes,
        );
        fuzz("decode_area_table", &area_table_bytes(), decode_area_table);
        fuzz(
            "decode_content_tuning",
            &content_tuning_bytes(),
            decode_content_tuning,
        );
        fuzz("decode_ui_maps", &ui_maps_bytes(), decode_ui_maps);
        fuzz(
            "decode_ui_map_assignments",
            &ui_map_assignments_bytes(),
            decode_ui_map_assignments,
        );
        fuzz(
            "decode_liquid_types",
            &liquid_types_bytes(),
            decode_liquid_types,
        );
    }
}
