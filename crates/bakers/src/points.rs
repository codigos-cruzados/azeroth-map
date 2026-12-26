//! Flight, transport and QuestieDB service points (port of `importer/src/wowmap_import/points.py`).
//!
//! Pure: the caller reads the Lua files and the `UiMapAssignment.db2` bytes, and this module parses them into
//! [`MapPoint`] values with their WGS 84 coordinates.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{Map, Value};
use wowread::addon_questiedb::{NpcRecord, SpawnsByNpc};
use wowread::db2_tables::UiMapAssignmentRow;

use crate::coords::wow_to_lng_lat;

/// Default distance, in yards, under which two spawns of the same NPC are one point.
pub const DEFAULT_SERVICE_DEDUP_YARDS: f64 = 8.0;

/// Maximum parent-zone hops when resolving a QuestieDB zone.
const MAX_PARENT_CHAIN_DEPTH: usize = 8;

/// Layer of the flight master points.
const FLIGHT_LAYER: &str = "flights";

/// Layer of the boat and zeppelin terminals.
const TRANSPORT_LAYER: &str = "transport";

/// Layer of the service NPC spawns.
const SERVICE_LAYER: &str = "services";

/// One point of the `map_points` table, ready to insert.
#[derive(Debug, Clone, PartialEq)]
pub struct MapPoint {
    /// Layer key, for example `services` or `flights`.
    pub layer: String,
    /// Point kind.
    pub kind: String,
    /// Icon key.
    pub icon: String,
    /// Map the point is on.
    pub map_id: u32,
    /// The NPC the point belongs to, if any.
    pub npc_id: Option<i32>,
    /// Label shown on the map.
    pub label: String,
    /// Optional second line of the label.
    pub sublabel: Option<String>,
    /// Extra properties stored as `jsonb`.
    pub meta: Map<String, Value>,
    /// Longitude in degrees.
    pub lng: f64,
    /// Latitude in degrees.
    pub lat: f64,
}

/// Resolves QuestieDB zone ids to `UiMapID` values (port of `ZoneResolver`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoneResolver {
    /// `AreaID -> UiMapID`, overrides already merged.
    pub area_to_uimap: HashMap<i64, i64>,
    /// `SubAreaID -> ParentAreaID`, overrides already merged.
    pub subzone_to_parent: HashMap<i64, i64>,
}

impl ZoneResolver {
    /// Resolves a zone id to its `UiMapID`, following parent zones.
    ///
    /// # Arguments
    ///
    /// * `zone_id` - QuestieDB zone id.
    ///
    /// # Returns
    ///
    /// The positive `UiMapID`, or `None` when the zone is unknown or explicitly suppressed.
    #[must_use]
    pub fn resolve_uimap_id(&self, zone_id: i64) -> Option<i64> {
        let mut current = zone_id;
        let mut visited = HashSet::new();
        for _ in 0..MAX_PARENT_CHAIN_DEPTH {
            if let Some(ui_map_id) = self.area_to_uimap.get(&current) {
                return (*ui_map_id > 0).then_some(*ui_map_id);
            }
            visited.insert(current);
            let parent = self.subzone_to_parent.get(&current)?;
            if visited.contains(parent) {
                return None;
            }
            current = *parent;
        }
        None
    }
}

/// Builds the zone resolver from the two QuestieDB zone Lua files.
///
/// # Arguments
///
/// * `area_text` - `areaIdToUiMapId.lua`.
/// * `subzone_text` - `subZoneToParentZone.lua`.
///
/// # Returns
///
/// The resolver, with the override tables merged on top of the base tables.
#[must_use]
pub fn load_zone_resolver(area_text: &str, subzone_text: &str) -> ZoneResolver {
    let area = parse_lua_quoted_int_tables(area_text);
    let subzone = parse_lua_quoted_int_tables(subzone_text);
    let mut area_to_uimap = area.get("areaIdToUiMapId").cloned().unwrap_or_default();
    if let Some(overrides) = area.get("areaIdToUiMapIdOverride") {
        area_to_uimap.extend(overrides.clone());
    }
    let mut subzone_to_parent = subzone
        .get("subZoneToParentZone")
        .cloned()
        .unwrap_or_default();
    if let Some(overrides) = subzone.get("subZoneToParentZoneOverride") {
        subzone_to_parent.extend(overrides.clone());
    }
    ZoneResolver {
        area_to_uimap,
        subzone_to_parent,
    }
}

/// Parses `OpenMap` flight nodes into `flights` points.
///
/// Nodes on continents the layout does not place are skipped.
///
/// # Arguments
///
/// * `lua_text` - Contents of `OpenMap/Data/Forever/FlightData.lua`.
///
/// # Returns
///
/// The points, in source order.
#[must_use]
pub fn parse_flight_data_lua(lua_text: &str) -> Vec<MapPoint> {
    let mut points = Vec::new();
    for line in extract_lua_table_lines(lua_text, "nodes") {
        let Some(node) = parse_flight_node(line) else {
            continue;
        };
        if !layout_contains(node.map_id) {
            continue;
        }
        let Some((lng, lat)) = wow_to_lng_lat(node.map_id, node.wow_x, node.wow_y) else {
            continue;
        };
        let (icon, faction) = match node.faction_bits {
            1 => ("flight_alliance", "alliance"),
            2 => ("flight_horde", "horde"),
            _ => ("flight_neutral", "neutral"),
        };
        let mut meta = Map::new();
        meta.insert("taxi_node_id".to_owned(), Value::from(node.node_id));
        meta.insert("faction".to_owned(), Value::from(faction));
        meta.insert("faction_bits".to_owned(), Value::from(node.faction_bits));
        if let Some(class) = &node.class_restriction {
            meta.insert("class".to_owned(), Value::from(class.clone()));
        }
        let sublabel = node
            .class_restriction
            .as_deref()
            .map(|class| format!("{} only", title_case(class)));
        points.push(MapPoint {
            layer: FLIGHT_LAYER.to_owned(),
            kind: "flight_master".to_owned(),
            icon: icon.to_owned(),
            map_id: node.map_id,
            npc_id: None,
            label: node.name,
            sublabel,
            meta,
            lng,
            lat,
        });
    }
    points
}

/// Returns whether the layout places a map.
///
/// # Arguments
///
/// * `map_id` - Continent map id.
///
/// # Returns
///
/// `true` when the map is in the layout.
fn layout_contains(map_id: u32) -> bool {
    crate::world::LAYOUT
        .iter()
        .any(|placement| placement.map_id == map_id)
}

/// Parses one `Places.lua` transport entry into a `transport` point list.
///
/// Entries on continents the layout does not place are skipped, as are identical terminals.
///
/// # Arguments
///
/// * `lua_text` - Contents of `OpenMap/Data/Forever/Places.lua`.
///
/// # Returns
///
/// The points, in source order.
#[must_use]
pub fn parse_places_transports_lua(lua_text: &str) -> Vec<MapPoint> {
    let mut points = Vec::new();
    let mut seen: BTreeSet<(String, String, u32, i64, i64)> = BTreeSet::new();
    for line in extract_lua_table_lines(lua_text, "transports") {
        let Some(entry) = parse_transport_entry(line) else {
            continue;
        };
        if !layout_contains(entry.map_id) {
            continue;
        }
        let Some(icon) = transport_icon(&entry.kind) else {
            continue;
        };
        let key = (
            entry.kind.clone(),
            entry.route.clone(),
            entry.map_id,
            (entry.wow_x * 10.0).round() as i64,
            (entry.wow_y * 10.0).round() as i64,
        );
        if !seen.insert(key) {
            continue;
        }
        let Some((lng, lat)) = wow_to_lng_lat(entry.map_id, entry.wow_x, entry.wow_y) else {
            continue;
        };
        let mut meta = Map::new();
        meta.insert("route".to_owned(), Value::from(entry.route.clone()));
        meta.insert("transport_kind".to_owned(), Value::from(entry.kind.clone()));
        meta.insert("to_map_id".to_owned(), Value::from(entry.to_map_id));
        meta.insert("to_x".to_owned(), Value::from(entry.to_x));
        meta.insert("to_y".to_owned(), Value::from(entry.to_y));
        if let Some(faction) = entry.faction {
            meta.insert("faction".to_owned(), Value::from(faction));
        }
        points.push(MapPoint {
            layer: TRANSPORT_LAYER.to_owned(),
            kind: entry.kind.clone(),
            icon: icon.to_owned(),
            map_id: entry.map_id,
            npc_id: None,
            label: entry.route.clone(),
            sublabel: Some(title_case(&entry.kind)),
            meta,
            lng,
            lat,
        });
    }
    points
}

/// Returns the icon key of a transport kind.
///
/// # Arguments
///
/// * `kind` - Lowercase transport kind.
///
/// # Returns
///
/// `boat`, `zeppelin`, or `None` for an unknown kind.
fn transport_icon(kind: &str) -> Option<&'static str> {
    match kind {
        "boat" => Some("boat"),
        "zeppelin" | "airship" => Some("zeppelin"),
        _ => None,
    }
}

/// Converts QuestieDB service NPC spawns into deduplicated `services` points.
///
/// # Arguments
///
/// * `npcs` - The decoded NPCs.
/// * `spawns_by_npc` - Spawn tables keyed by NPC id.
/// * `resolver` - Zone id resolver.
/// * `assignments` - `UiMapID -> UiMapAssignmentRow` index.
///
/// # Returns
///
/// The points, in NPC and source order.
#[must_use]
pub fn build_service_points(
    npcs: &[NpcRecord],
    spawns_by_npc: &SpawnsByNpc,
    resolver: &ZoneResolver,
    assignments: &BTreeMap<i64, UiMapAssignmentRow>,
) -> Vec<MapPoint> {
    let mut points = Vec::new();
    let radius_sq = DEFAULT_SERVICE_DEDUP_YARDS * DEFAULT_SERVICE_DEDUP_YARDS;
    for npc in npcs {
        if npc.category != "service" {
            continue;
        }
        let Some(npc_spawns) = spawns_by_npc.get(&npc.id) else {
            continue;
        };
        let service_kind = npc.service_kind.unwrap_or("vendor");
        let icon = if is_valid_service_icon(service_kind) {
            service_kind
        } else {
            "vendor"
        };
        let mut kept_by_map: HashMap<u32, Vec<(f64, f64)>> = HashMap::new();
        for (zone_id, coords) in npc_spawns {
            let Some(ui_map_id) = resolver.resolve_uimap_id(*zone_id) else {
                continue;
            };
            let Some(assignment) = assignments.get(&ui_map_id) else {
                continue;
            };
            let Ok(map_id) = u32::try_from(assignment.map_id) else {
                continue;
            };
            if !layout_contains(map_id) {
                continue;
            }
            let kept = kept_by_map.entry(map_id).or_default();
            for (x_pct, y_pct) in coords {
                if !x_pct.is_finite() || !y_pct.is_finite() {
                    continue;
                }
                if !(0.0..=100.0).contains(x_pct) || !(0.0..=100.0).contains(y_pct) {
                    continue;
                }
                let (wow_x, wow_y) = assignment.pct_to_wow_coords(*x_pct, *y_pct);
                if kept
                    .iter()
                    .any(|(px, py)| (wow_x - px).powi(2) + (wow_y - py).powi(2) <= radius_sq)
                {
                    continue;
                }
                let Some((lng, lat)) = wow_to_lng_lat(map_id, wow_x, wow_y) else {
                    continue;
                };
                kept.push((wow_x, wow_y));
                let mut meta = Map::new();
                meta.insert("faction".to_owned(), Value::from(npc.faction));
                meta.insert("zone_id".to_owned(), Value::from(*zone_id));
                meta.insert("ui_map_id".to_owned(), Value::from(ui_map_id));
                points.push(MapPoint {
                    layer: SERVICE_LAYER.to_owned(),
                    kind: service_kind.to_owned(),
                    icon: icon.to_owned(),
                    map_id,
                    npc_id: i32::try_from(npc.id).ok(),
                    label: npc.name.clone(),
                    sublabel: npc.subname.clone(),
                    meta,
                    lng,
                    lat,
                });
            }
        }
    }
    points
}

/// Tells whether a service kind has its own icon.
///
/// # Arguments
///
/// * `kind` - The service kind.
///
/// # Returns
///
/// `true` for the icon keys of `icons/index.json`.
fn is_valid_service_icon(kind: &str) -> bool {
    matches!(
        kind,
        "vendor"
            | "repair"
            | "innkeeper"
            | "banker"
            | "auctioneer"
            | "stable"
            | "class_trainer"
            | "prof_trainer"
            | "spirit"
            | "mailbox"
            | "barber"
            | "transmogrifier"
    )
}

/// Parses the `ZoneDB.private.<name> = [[ return { [k] = v, ... } ]]` tables of a QuestieDB Lua file.
///
/// # Arguments
///
/// * `lua_text` - File contents.
///
/// # Returns
///
/// Table name to its integer map.
#[must_use]
pub fn parse_lua_quoted_int_tables(lua_text: &str) -> HashMap<String, HashMap<i64, i64>> {
    const MARKER: &str = "ZoneDB.private.";
    let mut tables = HashMap::new();
    let mut rest = lua_text;
    while let Some(start) = rest.find(MARKER) {
        rest = &rest[start + MARKER.len()..];
        let name_len = rest
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            .count();
        if name_len == 0 {
            continue;
        }
        let name = &rest[..name_len];
        rest = &rest[name_len..];
        let Some(open) = rest.find("[[") else {
            continue;
        };
        let body_start = open + 2;
        let Some(close) = rest[body_start..].find("]]") else {
            continue;
        };
        let body = &rest[body_start..body_start + close];
        let body = body.split_once('{').map_or(body, |(_, inner)| inner);
        let body = body.rsplit_once('}').map_or(body, |(inner, _)| inner);
        let mut mapping = HashMap::new();
        for line in body.lines() {
            if let Some((key, value)) = parse_int_entry(line) {
                mapping.insert(key, value);
            }
        }
        tables.insert(name.to_owned(), mapping);
        rest = &rest[body_start + close + 2..];
    }
    tables
}

/// Parses a `[key] = value` line of an integer Lua table.
///
/// # Arguments
///
/// * `line` - One line.
///
/// # Returns
///
/// The key and value, or `None` when the line is not an entry.
fn parse_int_entry(line: &str) -> Option<(i64, i64)> {
    let line = line.trim_start();
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let key: i64 = rest[..close].trim().parse().ok()?;
    let rest = rest[close + 1..].trim_start().strip_prefix('=')?;
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let value: i64 = digits.parse().ok()?;
    Some((key, value))
}

/// One parsed flight node.
struct FlightNode {
    /// Taxi node id.
    node_id: i64,
    /// Display name.
    name: String,
    /// Continent map id.
    map_id: u32,
    /// WoW north/south coordinate.
    wow_x: f64,
    /// WoW west/east coordinate.
    wow_y: f64,
    /// Faction bits.
    faction_bits: i64,
    /// Optional class restriction.
    class_restriction: Option<String>,
}

/// Parses one `[id] = { "Name", map, x, y, faction, "Class" }` line.
///
/// # Arguments
///
/// * `line` - One line of the `nodes` table.
///
/// # Returns
///
/// The node, or `None` when the line does not match.
fn parse_flight_node(line: &str) -> Option<FlightNode> {
    let line = line.trim_start();
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let node_id: i64 = rest[..close].trim().parse().ok()?;
    let rest = rest[close + 1..]
        .trim_start()
        .strip_prefix('=')?
        .trim_start();
    let body = rest.strip_prefix('{')?;
    let end = body.rfind('}')?;
    let mut fields = LuaFields::new(&body[..end]);
    let name = fields.string()?;
    let map_id = u32::try_from(fields.integer()?).ok()?;
    let wow_x = fields.number()?;
    let wow_y = fields.number()?;
    let faction_bits = fields.integer()?;
    let class_restriction = fields.string();
    Some(FlightNode {
        node_id,
        name,
        map_id,
        wow_x,
        wow_y,
        faction_bits,
        class_restriction,
    })
}

/// One parsed transport terminal.
struct TransportEntry {
    /// Lowercase kind.
    kind: String,
    /// Route name.
    route: String,
    /// Origin map id.
    map_id: u32,
    /// Origin WoW `x`.
    wow_x: f64,
    /// Origin WoW `y`.
    wow_y: f64,
    /// Destination map id.
    to_map_id: i64,
    /// Destination WoW `x`.
    to_x: f64,
    /// Destination WoW `y`.
    to_y: f64,
    /// Optional faction of the trailing key/value list.
    faction: Option<String>,
}

/// Parses one `{ "kind", "route", map, x, y, to_map, to_x, to_y ... }` line.
///
/// # Arguments
///
/// * `line` - One line of the `transports` table.
///
/// # Returns
///
/// The entry, or `None` when the line does not match.
fn parse_transport_entry(line: &str) -> Option<TransportEntry> {
    let body = line.trim_start().strip_prefix('{')?;
    let end = body.rfind('}')?;
    let body = &body[..end];
    let mut fields = LuaFields::new(body);
    let kind = fields.string()?.to_lowercase();
    let route = fields.string()?;
    let map_id = u32::try_from(fields.integer()?).ok()?;
    let wow_x = fields.number()?;
    let wow_y = fields.number()?;
    let to_map_id = fields.integer()?;
    let to_x = fields.number()?;
    let to_y = fields.number()?;
    let trailing = fields.remaining();
    let faction = faction_value(trailing);
    Some(TransportEntry {
        kind,
        route,
        map_id,
        wow_x,
        wow_y,
        to_map_id,
        to_x,
        to_y,
        faction,
    })
}

/// Reads `faction = "<value>"` from the trailing fields of a transport entry.
///
/// # Arguments
///
/// * `text` - The trailing text.
///
/// # Returns
///
/// The lowercase faction, or `None`.
fn faction_value(text: &str) -> Option<String> {
    let start = text.find("faction")?;
    let rest = text[start + "faction".len()..]
        .trim_start()
        .strip_prefix('=')?;
    let rest = rest.trim_start().strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_lowercase())
}

/// A tiny cursor over the comma-separated fields of one Lua entry.
struct LuaFields<'a> {
    /// Remaining text.
    rest: &'a str,
}

impl<'a> LuaFields<'a> {
    /// Creates a cursor.
    ///
    /// # Arguments
    ///
    /// * `text` - The entry body.
    ///
    /// # Returns
    ///
    /// The cursor.
    fn new(text: &'a str) -> Self {
        Self { rest: text }
    }

    /// Skips spaces, commas and line breaks.
    fn skip_separators(&mut self) {
        self.rest = self
            .rest
            .trim_start_matches(|character: char| character.is_whitespace() || character == ',');
    }

    /// Reads a double-quoted string.
    ///
    /// # Returns
    ///
    /// The unescaped string, or `None` when the next field is not a string.
    fn string(&mut self) -> Option<String> {
        self.skip_separators();
        let rest = self.rest.strip_prefix('"')?;
        let mut out = String::new();
        let mut escaped = false;
        for (index, character) in rest.char_indices() {
            if escaped {
                out.push(character);
                escaped = false;
                continue;
            }
            match character {
                '\\' => escaped = true,
                '"' => {
                    self.rest = &rest[index + 1..];
                    return Some(out);
                }
                other => out.push(other),
            }
        }
        None
    }

    /// Reads a number, integer or decimal.
    ///
    /// # Returns
    ///
    /// The value, or `None` when the next field is not a number.
    fn number(&mut self) -> Option<f64> {
        self.skip_separators();
        let length = self
            .rest
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.'))
            .count();
        if length == 0 {
            return None;
        }
        let value = self.rest[..length].parse().ok()?;
        self.rest = &self.rest[length..];
        Some(value)
    }

    /// Reads an integer.
    ///
    /// # Returns
    ///
    /// The value, or `None` when the next field is not an integer.
    fn integer(&mut self) -> Option<i64> {
        self.number().map(|value| value as i64)
    }

    /// Returns the remaining text.
    ///
    /// # Returns
    ///
    /// The unread text.
    fn remaining(&self) -> &'a str {
        self.rest
    }
}

/// Extracts the lines inside a named `field = { ... }` table.
///
/// # Arguments
///
/// * `text` - The Lua source.
/// * `field_name` - The table key.
///
/// # Returns
///
/// The lines strictly inside the block.
fn extract_lua_table_lines<'a>(text: &'a str, field_name: &str) -> Vec<&'a str> {
    let mut lines = Vec::new();
    let mut inside = false;
    let mut depth = 0_i32;
    for line in text.lines() {
        if !inside {
            let trimmed = line.trim_start();
            let Some(rest) = trimmed.strip_prefix(field_name) else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(rest) = rest.strip_prefix('=') else {
                continue;
            };
            if rest.trim_start().starts_with('{') {
                inside = true;
                depth = 1;
            }
            continue;
        }
        let code = line.split_once("--").map_or(line, |(code, _)| code);
        depth += code.matches('{').count() as i32 - code.matches('}').count() as i32;
        if depth <= 0 {
            break;
        }
        lines.push(line);
    }
    lines
}

/// Capitalises a lowercase word the way Python's `str.capitalize()` does.
///
/// # Arguments
///
/// * `text` - The word.
///
/// # Returns
///
/// The word with its first character uppercase and the rest lowercase.
fn title_case(text: &str) -> String {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) => {
            first.to_uppercase().collect::<String>() + &characters.as_str().to_lowercase()
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flight_node_is_parsed() {
        let point = parse_flight_node(
            r#"  [7] = { "Stormwind, Elwynn", 0, -8840.5, 490.25, 1, "Hunter" },"#,
        )
        .expect("node");
        assert_eq!(point.name, "Stormwind, Elwynn");
        assert_eq!(point.map_id, 0);
        assert_eq!(point.class_restriction.as_deref(), Some("Hunter"));
    }

    #[test]
    fn zone_tables_merge_in_the_resolver() {
        let area = r"ZoneDB.private.areaIdToUiMapId = [[ return { [12] = 37, } ]]";
        let subzone = r"ZoneDB.private.subZoneToParentZone = [[ return { [13] = 12, } ]]";
        let resolver = load_zone_resolver(area, subzone);
        assert_eq!(resolver.resolve_uimap_id(13), Some(37));
    }

    #[test]
    fn a_transport_terminal_is_parsed() {
        let entry = parse_transport_entry(
            r#"  { "boat", "Ratchet - Booty Bay", 1, 100.0, 200.0, 0, -300.0, 400.0, faction = "Neutral" },"#,
        )
        .expect("entry");
        assert_eq!(entry.kind, "boat");
        assert_eq!(entry.faction.as_deref(), Some("neutral"));
        assert_eq!(entry.to_x, -300.0);
    }

    #[test]
    fn flight_transport_and_service_points_project_dedup_and_filter() {
        let flights_lua = r#"
nodes = {
  [1] = { "Stormwind", 0, -8840.5, 490.25, 1, "Hunter" },
  [2] = { "Orgrimmar", 1, 1676.0, -4315.0, 2 },
  [3] = { "Neutral", 0, -8000.0, 400.0, 3 },
  [4] = { "Skipped", 999, 0.0, 0.0, 1 },
}
"#;
        let flights = parse_flight_data_lua(flights_lua);
        assert_eq!(flights.len(), 3);
        assert_eq!(flights[0].icon, "flight_alliance");
        assert_eq!(flights[0].sublabel.as_deref(), Some("Hunter only"));
        assert_eq!(flights[1].icon, "flight_horde");
        assert_eq!(flights[2].icon, "flight_neutral");

        let transports_lua = r#"
transports = {
  { "boat", "Ratchet - Booty Bay", 1, 100.0, 200.0, 0, -300.0, 400.0, faction = "Neutral" },
  { "boat", "Ratchet - Booty Bay", 1, 100.0, 200.0, 0, -300.0, 400.0 },
  { "zeppelin", "Org - UC", 1, 10.0, 20.0, 0, 30.0, 40.0 },
  { "portal", "Unknown", 1, 10.0, 20.0, 0, 30.0, 40.0 },
  { "boat", "OtherMap", 999, 10.0, 20.0, 0, 30.0, 40.0 },
}
"#;
        let transports = parse_places_transports_lua(transports_lua);
        assert_eq!(transports.len(), 2);
        assert_eq!(transports[0].icon, "boat");
        assert_eq!(transports[1].icon, "zeppelin");

        let resolver = load_zone_resolver(
            "ZoneDB.private.areaIdToUiMapId = [[ return { [12] = 1429 } ]]",
            "ZoneDB.private.subZoneToParentZone = [[ return { [13] = 12, [14] = 15, [15] = 14 } ]]",
        );
        assert_eq!(resolver.resolve_uimap_id(13), Some(1429));
        assert_eq!(resolver.resolve_uimap_id(14), None);

        let mut assignments = BTreeMap::new();
        assignments.insert(
            1429,
            UiMapAssignmentRow {
                id: 1,
                ui_map_id: 1429,
                order_index: 0,
                map_id: 0,
                area_id: 12,
                ui_min: [0.0, 0.0],
                ui_max: [1.0, 1.0],
                region: [-10000.0, -2000.0, 0.0, -8000.0, 0.0, 0.0],
            },
        );
        let npcs = vec![
            NpcRecord {
                id: 50,
                name: "Bob".to_owned(),
                subname: Some("Innkeeper".to_owned()),
                faction: "alliance",
                category: "service",
                service_kind: Some("innkeeper"),
                rank: 0,
                npc_flags: 128,
            },
            NpcRecord {
                id: 51,
                name: "Guard".to_owned(),
                subname: None,
                faction: "alliance",
                category: "normal",
                service_kind: None,
                rank: 0,
                npc_flags: 0,
            },
        ];
        let mut spawns = SpawnsByNpc::new();
        spawns.insert(
            50,
            vec![(13, vec![(50.0, 50.0), (50.01, 50.01), (150.0, 50.0)])],
        );
        let services = build_service_points(&npcs, &spawns, &resolver, &assignments);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].icon, "innkeeper");
        assert_eq!(services[0].npc_id, Some(50));
    }
}
