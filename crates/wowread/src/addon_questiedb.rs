//! `QuestieDB` Forever NPC decoding: the `X-Npc-<id>-S` lines of `QuestieDB_Forever.toc`, the base64 layer, the NPC metadata
//! list and the `OpenMap` classification.
//!
//! Pure: the caller reads the TOC file and passes its text in. Mirrors `importer/src/wowmap_import/npcs.py`
//! (`parse_questiedb_toc`, `classify_npc`, `decode_questiedb_value`, `OPENMAP_ICON_MAP`). Lines follow Python's
//! universal-newline reading of the file, and base64 follows `base64.b64decode` in its default non-validating mode.
//! Integer fields are `i128` because Python integers have no width; the database layer checks the column ranges.

use std::collections::{BTreeMap, HashMap};

use crate::addon_cbor::{CborValue, decode_cbor};
use crate::error::{Result, format_error};

/// Service flag bits of the `QuestieDB` `npcFlags` field (the `WoW` `UNIT_NPC_FLAG_*` values).
pub struct NpcFlag;

impl NpcFlag {
    /// No service flag.
    pub const NONE: i128 = 0;
    /// The NPC offers a gossip menu.
    pub const GOSSIP: i128 = 1;
    /// The NPC gives quests.
    pub const QUEST_GIVER: i128 = 2;
    /// The NPC sells items.
    pub const VENDOR: i128 = 4;
    /// The NPC is a flight master.
    pub const FLIGHT_MASTER: i128 = 8;
    /// The NPC trains a class or a profession.
    pub const TRAINER: i128 = 16;
    /// The NPC is a spirit healer.
    pub const SPIRIT_HEALER: i128 = 32;
    /// The NPC is a spirit guide.
    pub const SPIRIT_GUIDE: i128 = 64;
    /// The NPC is an innkeeper.
    pub const INNKEEPER: i128 = 128;
    /// The NPC is a banker.
    pub const BANKER: i128 = 256;
    /// The NPC sells guild charters.
    pub const PETITIONER: i128 = 512;
    /// The NPC sells tabards.
    pub const TABARD_DESIGNER: i128 = 1024;
    /// The NPC is a battlemaster.
    pub const BATTLEMASTER: i128 = 2048;
    /// The NPC is an auctioneer.
    pub const AUCTIONEER: i128 = 4096;
    /// The NPC is a stable master.
    pub const STABLEMASTER: i128 = 8192;
    /// The NPC repairs items.
    pub const REPAIR: i128 = 16384;
    /// The NPC is a barber.
    pub const BARBER: i128 = 33_554_432;
    /// The NPC is a transmogrifier.
    pub const TRANSMOGRIFIER: i128 = 536_870_912;
}

/// Creature entry of the spirit healer, classified as a spirit service whatever its flags say.
const SPIRIT_HEALER_NPC_ID: i128 = 6491;

/// Service flags in the order the classifier tests them; the first flag set decides the service kind.
const SERVICE_PRIORITY: [(i128, &str); 8] = [
    (NpcFlag::REPAIR, "repair"),
    (NpcFlag::AUCTIONEER, "auctioneer"),
    (NpcFlag::BANKER, "banker"),
    (NpcFlag::INNKEEPER, "innkeeper"),
    (NpcFlag::STABLEMASTER, "stable"),
    (NpcFlag::BARBER, "barber"),
    (NpcFlag::TRANSMOGRIFIER, "transmogrifier"),
    (NpcFlag::VENDOR, "vendor"),
];

/// Words in a trainer's subname that mark a class trainer; any other trainer is a profession trainer.
const CLASS_TRAINER_KEYWORDS: [&str; 9] = [
    "warrior", "paladin", "hunter", "rogue", "priest", "shaman", "mage", "warlock", "druid",
];

/// `OpenMap` icon texture of each icon key, in the Python dictionary's order. Keys are the service kinds, the flight master
/// key and the rank keys.
pub const OPENMAP_ICON_MAP: [(&str, &str); 18] = [
    ("vendor", r"Interface\GossipFrame\VendorGossipIcon"),
    ("repair", r"Interface\Minimap\Tracking\Repair"),
    ("innkeeper", r"Interface\Minimap\Tracking\Innkeeper"),
    ("banker", r"Interface\Minimap\Tracking\Banker"),
    ("mailbox", r"Interface\Minimap\Tracking\Mailbox"),
    ("auctioneer", r"Interface\Minimap\Tracking\Auctioneer"),
    ("stable", r"Interface\Minimap\Tracking\StableMaster"),
    ("class_trainer", r"Interface\Minimap\Tracking\Class"),
    ("prof_trainer", r"Interface\Minimap\Tracking\Profession"),
    ("spirit", r"Interface\Minimap\ObjectIcons"),
    ("flight_master", r"Interface\Minimap\Tracking\FlightMaster"),
    ("barber", r"Interface\Minimap\Tracking\Barbershop"),
    (
        "transmogrifier",
        r"Interface\Minimap\Tracking\Transmogrifier",
    ),
    ("rare", r"Interface\TargetingFrame\UI-RaidTargetingIcon_8"),
    (
        "rare_elite",
        r"Interface\TargetingFrame\UI-RaidTargetingIcon_8",
    ),
    ("elite", r"Interface\TargetingFrame\UI-RaidTargetingIcon_1"),
    ("boss", r"Interface\TargetingFrame\UI-TargetingFrame-Skull"),
    ("normal", r"Interface\Minimap\ObjectIcons"),
];

/// One NPC decoded from `QuestieDB` Forever, as the importer stores it in the `npcs` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpcRecord {
    /// Creature entry id, the key of the `npcs` table.
    pub id: i128,
    /// Display name; `NPC <id>` when the source name is empty.
    pub name: String,
    /// Subname (title), or `None` when the source has none.
    pub subname: Option<String>,
    /// `alliance`, `horde` or `neutral`.
    pub faction: &'static str,
    /// `service`, `flight_master`, `normal`, `elite`, `rare`, `rare_elite` or `boss`.
    pub category: &'static str,
    /// The service kind for a `service` category, or `None`.
    pub service_kind: Option<&'static str>,
    /// Creature rank: 0 normal, 1 elite, 2 rare elite, 3 boss, 4 rare; any other value counts as normal in the category.
    pub rank: i128,
    /// The raw `npcFlags` bitmask.
    pub npc_flags: i128,
}

/// Classifies an NPC into `(category, service_kind, icon key)`.
///
/// Flight masters win first; then the spirit healer entry and the spirit flags; then the service flags in
/// [`SERVICE_PRIORITY`]; then trainers, split by subname; then the rank decides the category.
///
/// # Arguments
///
/// * `npc_id` - Creature entry id.
/// * `npc_flags` - The `npcFlags` bitmask.
/// * `rank` - The creature rank.
/// * `subname` - The subname, if any; used to tell class trainers from profession trainers.
///
/// # Returns
///
/// The category, the service kind (`None` unless the NPC is a service) and the icon key.
#[must_use]
pub fn classify_npc(
    npc_id: i128,
    npc_flags: i128,
    rank: i128,
    subname: Option<&str>,
) -> (&'static str, Option<&'static str>, &'static str) {
    if npc_flags & NpcFlag::FLIGHT_MASTER != 0 {
        return ("flight_master", None, "flight_master");
    }
    if npc_id == SPIRIT_HEALER_NPC_ID
        || npc_flags & (NpcFlag::SPIRIT_HEALER | NpcFlag::SPIRIT_GUIDE) != 0
    {
        return ("service", Some("spirit"), "spirit");
    }
    for (flag, service_kind) in SERVICE_PRIORITY {
        if npc_flags & flag != 0 {
            return ("service", Some(service_kind), service_kind);
        }
    }
    if npc_flags & NpcFlag::TRAINER != 0 {
        let lowered = subname.unwrap_or("").to_lowercase();
        let is_class = CLASS_TRAINER_KEYWORDS
            .iter()
            .any(|keyword| lowered.contains(*keyword));
        let trainer_kind = if is_class {
            "class_trainer"
        } else {
            "prof_trainer"
        };
        return ("service", Some(trainer_kind), trainer_kind);
    }
    let category = match rank {
        1 => "elite",
        2 => "rare_elite",
        3 => "boss",
        4 => "rare",
        _ => "normal",
    };
    (category, None, category)
}

/// Decodes a base64 string the way Python's `base64.b64decode` does in its default non-validating mode.
///
/// Characters outside the base64 alphabet are skipped. A `=` after at least two data characters of a quad ends the
/// input once the quad is complete, and the rest is ignored. Otherwise the input must end on a full quad.
///
/// # Arguments
///
/// * `payload` - The base64 text, with the TOC `~` chunk markers already removed.
///
/// # Returns
///
/// The decoded bytes.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the text is not ASCII, or when it ends with an incomplete quad (one
/// leftover data character, or two or three without padding).
pub fn decode_base64(payload: &str) -> Result<Vec<u8>> {
    if !payload.is_ascii() {
        return Err(format_error(
            "string argument should contain only ASCII characters",
        ));
    }
    let mut out = Vec::with_capacity(payload.len() / 4 * 3);
    let mut quad_pos: u8 = 0;
    let mut pads: usize = 0;
    let mut data_chars: usize = 0;
    let mut leftchar: u8 = 0;
    for &byte in payload.as_bytes() {
        if byte == b'=' {
            if quad_pos >= 2 {
                pads += 1;
                if usize::from(quad_pos) + pads >= 4 {
                    return Ok(out);
                }
            }
            continue;
        }
        let Some(value) = base64_value(byte) else {
            continue;
        };
        pads = 0;
        data_chars += 1;
        match quad_pos {
            0 => {
                quad_pos = 1;
                leftchar = value;
            }
            1 => {
                quad_pos = 2;
                out.push((leftchar << 2) | (value >> 4));
                leftchar = value & 0x0F;
            }
            2 => {
                quad_pos = 3;
                out.push((leftchar << 4) | (value >> 2));
                leftchar = value & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push((leftchar << 6) | value);
                leftchar = 0;
            }
        }
    }
    match quad_pos {
        0 => Ok(out),
        1 => Err(format_error(format!(
            "Invalid base64-encoded string: number of data characters ({data_chars}) cannot be 1 more than a multiple of 4"
        ))),
        _ => Err(format_error("Incorrect padding")),
    }
}

/// Value of one base64 alphabet character (`A-Z`, `a-z`, `0-9`, `+`, `/`).
///
/// # Arguments
///
/// * `byte` - The ASCII byte.
///
/// # Returns
///
/// The 6-bit value, or `None` for a byte outside the alphabet.
fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes a base64 CBOR payload of a `QuestieDB` entry into a CBOR item.
///
/// # Arguments
///
/// * `payload` - The base64 text of one entry, chunks already joined.
///
/// # Returns
///
/// The first CBOR item of the decoded bytes.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the base64 layer or the CBOR layer fails.
pub fn decode_questiedb_value(payload: &str) -> Result<CborValue> {
    let raw = decode_base64(payload)?;
    decode_cbor(&raw)
}

/// Decodes the NPC entries of `QuestieDB_Forever.toc`.
///
/// Each `## X-Npc-<id>-S:` line contributes one chunk of its entry, in file order; the chunks of an entry are joined
/// after their leading `~` markers are removed. Entries come out in the order their id first appears. An entry whose
/// decoded value is not a list of at least 15 items is skipped.
///
/// # Arguments
///
/// * `text` - The full text of the TOC file.
///
/// # Returns
///
/// The decoded NPCs, every one classified.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when an id is out of the `i128` range, or when any entry fails to decode
/// (the whole file is rejected, as the Python importer does).
pub fn parse_toc(text: &str) -> Result<Vec<NpcRecord>> {
    Ok(parse_toc_with_spawns(text)?.0)
}

/// One zone's `QuestieDB` spawn percentages (`x_pct`, `y_pct`, both in `0..100`), with the zone id.
pub type NpcZoneSpawns = (i64, Vec<(f64, f64)>);

/// Spawn tables of the TOC, keyed by NPC id; the zones keep the source order.
pub type SpawnsByNpc = BTreeMap<i128, Vec<NpcZoneSpawns>>;

/// One chunk of an NPC entry or of its spawn table.
struct TocChunk {
    /// NPC creature entry.
    npc_id: i128,
    /// `true` for an `X-Npc-<id>-7` spawn chunk, `false` for an `X-Npc-<id>-S` metadata chunk.
    spawns: bool,
    /// Chunk index, or `None` when the line carries no index.
    index: Option<usize>,
    /// The payload, without its leading `~`.
    payload: String,
}

/// Grouped chunks of one TOC entry: `(npc_id, is_spawns, chunks)`.
type ChunkGroup = (i128, bool, Vec<(usize, String)>);

/// Decodes the NPC entries of `QuestieDB_Forever.toc` together with their spawn tables.
///
/// Supports dense CBOR arrays and sparse 1-based CBOR maps, chunks split across several lines, and both split
/// `X-Npc-<id>-7` spawn entries and the inline field 6 of the metadata entry.
///
/// # Arguments
///
/// * `text` - The full text of the TOC file.
///
/// # Returns
///
/// The decoded NPCs and the spawn tables keyed by NPC id.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when an id is out of the `i128` range, or when any entry fails to decode.
pub fn parse_toc_with_spawns(text: &str) -> Result<(Vec<NpcRecord>, SpawnsByNpc)> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut groups: Vec<ChunkGroup> = Vec::new();
    let mut slot_of: HashMap<(i128, bool), usize> = HashMap::new();
    for line in normalized.split('\n') {
        let Some(chunk) = parse_toc_line(line)? else {
            continue;
        };
        let index = chunk.index.unwrap_or_else(|| {
            groups
                .iter()
                .find(|(id, spawns, _)| *id == chunk.npc_id && *spawns == chunk.spawns)
                .map_or(0, |(_, _, chunks)| chunks.len())
        });
        let slot = if let Some(slot) = slot_of.get(&(chunk.npc_id, chunk.spawns)) {
            *slot
        } else {
            groups.push((chunk.npc_id, chunk.spawns, Vec::new()));
            let slot = groups.len() - 1;
            slot_of.insert((chunk.npc_id, chunk.spawns), slot);
            slot
        };
        groups[slot]
            .2
            .push((index, chunk.payload.trim_start_matches('~').to_owned()));
    }

    let mut metadata: Vec<(i128, Vec<(usize, String)>)> = Vec::new();
    let mut spawn_chunks: BTreeMap<i128, Vec<(usize, String)>> = BTreeMap::new();
    for (npc_id, spawns, chunks) in groups {
        if spawns {
            spawn_chunks.insert(npc_id, chunks);
        } else {
            metadata.push((npc_id, chunks));
        }
    }

    let mut records = Vec::new();
    let mut spawns_by_npc: SpawnsByNpc = BTreeMap::new();
    for (npc_id, mut chunks) in metadata {
        chunks.sort_by_key(|(index, _)| *index);
        let payload: String = chunks.into_iter().map(|(_, chunk)| chunk).collect();
        let decoded = decode_questiedb_value(&payload)?;
        let (CborValue::Array(_) | CborValue::Map(_)) = decoded else {
            continue;
        };
        let name = text_field(field(&decoded, 0)).unwrap_or_else(|| format!("NPC {npc_id}"));
        let rank = integer_field(field(&decoded, 5));
        let faction = match text_field(field(&decoded, 12)).as_deref() {
            Some("A") => "alliance",
            Some("H") => "horde",
            _ => "neutral",
        };
        let subname = text_field(field(&decoded, 13));
        let npc_flags = integer_field(field(&decoded, 14));
        let (category, service_kind, _) = classify_npc(npc_id, npc_flags, rank, subname.as_deref());
        records.push(NpcRecord {
            id: npc_id,
            name,
            subname,
            faction,
            category,
            service_kind,
            rank,
            npc_flags,
        });

        let raw_spawns = match spawn_chunks.get(&npc_id) {
            Some(chunks) => {
                let mut chunks = chunks.clone();
                chunks.sort_by_key(|(index, _)| *index);
                let payload: String = chunks.into_iter().map(|(_, chunk)| chunk).collect();
                Some(decode_questiedb_value(&payload)?)
            }
            None => field(&decoded, 6).cloned(),
        };
        let parsed = parse_spawns_table(raw_spawns.as_ref());
        if !parsed.is_empty() {
            spawns_by_npc.insert(npc_id, parsed);
        }
    }
    Ok((records, spawns_by_npc))
}

/// Matches one TOC line and returns its chunk, when it is an NPC or spawn entry.
///
/// The line must be `## X-Npc-<id>-S[-<chunk>]: <payload>` or `## X-Npc-<id>-7[-<chunk>]: <payload>`. A payload that
/// is only a `~<count>~` marker is skipped.
///
/// # Arguments
///
/// * `line` - One line of the TOC, without its terminator.
///
/// # Returns
///
/// The chunk, or `None` when the line is not a chunk.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the id or the chunk index does not fit in `i128`.
fn parse_toc_line(line: &str) -> Result<Option<TocChunk>> {
    let trimmed = line.trim_start_matches(is_python_space);
    let Some(rest) = trimmed.strip_prefix("##") else {
        return Ok(None);
    };
    let rest = rest.trim_start_matches(is_python_space);
    let Some(rest) = rest.strip_prefix("X-Npc-") else {
        return Ok(None);
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return Ok(None);
    }
    let npc_id: i128 = digits
        .parse()
        .map_err(|_| crate::error::format_error(format!("NPC id {digits} is out of range")))?;
    let rest = &rest[digits.len()..];
    let (spawns, rest) = if let Some(rest) = rest.strip_prefix("-S") {
        (false, rest)
    } else if let Some(rest) = rest.strip_prefix("-7") {
        (true, rest)
    } else {
        return Ok(None);
    };
    let (index, rest) = match rest.strip_prefix('-') {
        Some(rest) => {
            let chunk: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if chunk.is_empty() {
                return Ok(None);
            }
            let index: usize = chunk.parse().map_err(|_| {
                crate::error::format_error(format!("chunk index {chunk} is out of range"))
            })?;
            (Some(index), &rest[chunk.len()..])
        }
        None => (None, rest),
    };
    let Some(payload) = rest.strip_prefix(':') else {
        return Ok(None);
    };
    let payload = payload.trim_matches(is_python_space);
    if is_chunk_count(payload) {
        return Ok(None);
    }
    Ok(Some(TocChunk {
        npc_id,
        spawns,
        index,
        payload: payload.to_owned(),
    }))
}

/// Tells whether a payload is only a `~<count>~` chunk marker.
///
/// # Arguments
///
/// * `payload` - The trimmed payload.
///
/// # Returns
///
/// `true` for a bare count marker.
fn is_chunk_count(payload: &str) -> bool {
    payload.len() >= 3
        && payload.starts_with('~')
        && payload.ends_with('~')
        && payload[1..payload.len() - 1]
            .bytes()
            .all(|byte| byte.is_ascii_digit())
}

/// Reads one field of a decoded entry, dense (0-based index) or sparse (1-based map key).
///
/// # Arguments
///
/// * `decoded` - The decoded entry.
/// * `index_0` - The zero-based field index.
///
/// # Returns
///
/// The field, or `None` when it is absent.
fn field(decoded: &CborValue, index_0: usize) -> Option<&CborValue> {
    match decoded {
        CborValue::Array(items) => items.get(index_0),
        CborValue::Map(entries) => entries
            .iter()
            .find(|(key, _)| matches!(key, CborValue::Int(value) if *value == index_0 as i128 + 1))
            .map(|(_, value)| value),
        _ => None,
    }
}

/// Converts a decoded field to text, the way the Python `_decode_cbor_text` does.
///
/// # Arguments
///
/// * `value` - The field.
///
/// # Returns
///
/// The text, or `None` when the field is absent or empty.
fn text_field(value: Option<&CborValue>) -> Option<String> {
    match value? {
        CborValue::Null => None,
        CborValue::Bytes(bytes) => {
            let text = String::from_utf8_lossy(bytes).into_owned();
            (!text.is_empty()).then_some(text)
        }
        other => {
            let text = other.py_str();
            (!text.is_empty()).then_some(text)
        }
    }
}

/// Reads a decoded field as an integer, `0` when it is not one.
///
/// # Arguments
///
/// * `value` - The field.
///
/// # Returns
///
/// The integer value.
fn integer_field(value: Option<&CborValue>) -> i128 {
    match value {
        Some(CborValue::Int(number)) => *number,
        Some(CborValue::Bool(flag)) => i128::from(*flag),
        _ => 0,
    }
}

/// Normalises a decoded spawn table into `zone_id -> [(x_pct, y_pct), ...]`.
///
/// # Arguments
///
/// * `raw` - The decoded spawns value: a map of zone id to coordinate pairs.
///
/// # Returns
///
/// The clean zones, in source order, and their coordinate pairs.
fn parse_spawns_table(raw: Option<&CborValue>) -> Vec<NpcZoneSpawns> {
    let Some(CborValue::Map(entries)) = raw else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for (zone_key, coord_entries) in entries {
        let CborValue::Int(zone_id) = zone_key else {
            continue;
        };
        let CborValue::Array(pairs) = coord_entries else {
            continue;
        };
        let mut coords = Vec::new();
        for pair in pairs {
            let CborValue::Array(items) = pair else {
                continue;
            };
            if items.len() < 2 {
                continue;
            }
            if let (Some(x), Some(y)) = (number(&items[0]), number(&items[1])) {
                coords.push((x, y));
            }
        }
        if !coords.is_empty() {
            result.push((i64::try_from(*zone_id).unwrap_or_default(), coords));
        }
    }
    result
}

/// Reads a decoded number as `f64`.
///
/// # Arguments
///
/// * `value` - The decoded item.
///
/// # Returns
///
/// The value for an integer or a float, `None` for anything else.
#[allow(
    clippy::cast_precision_loss,
    reason = "matches Python float conversion for large integers"
)]
fn number(value: &CborValue) -> Option<f64> {
    match value {
        CborValue::Int(number) => Some(*number as f64),
        CborValue::Float(number) => Some(*number),
        _ => None,
    }
}

/// Whether a character is whitespace for Python's `\s` and `str.isspace()`.
///
/// # Arguments
///
/// * `character` - The character to test.
///
/// # Returns
///
/// `true` for the Unicode whitespace characters and the information separators `U+001C` to `U+001F`.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1C}'..='\u{1F}').contains(&character)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_b64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(char::from(TABLE[((triple >> 18) & 0x3F) as usize]));
            out.push(char::from(TABLE[((triple >> 12) & 0x3F) as usize]));
            out.push(if chunk.len() > 1 {
                char::from(TABLE[((triple >> 6) & 0x3F) as usize])
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                char::from(TABLE[(triple & 0x3F) as usize])
            } else {
                '='
            });
        }
        out
    }

    fn cbor_text(s: &str) -> Vec<u8> {
        let len = u8::try_from(s.len()).expect("short");
        let mut out = vec![0x60 | len];
        out.extend_from_slice(s.as_bytes());
        out
    }

    fn cbor_uint(v: u8) -> Vec<u8> {
        if v <= 23 { vec![v] } else { vec![0x18, v] }
    }

    #[test]
    fn classify_npc_respects_priority_trainers_and_ranks() {
        assert_eq!(
            classify_npc(1, NpcFlag::FLIGHT_MASTER | NpcFlag::REPAIR, 0, None),
            ("flight_master", None, "flight_master")
        );
        assert_eq!(
            classify_npc(SPIRIT_HEALER_NPC_ID, NpcFlag::NONE, 0, None),
            ("service", Some("spirit"), "spirit")
        );
        assert_eq!(
            classify_npc(2, NpcFlag::SPIRIT_GUIDE, 0, None),
            ("service", Some("spirit"), "spirit")
        );
        assert_eq!(
            classify_npc(3, NpcFlag::REPAIR | NpcFlag::VENDOR, 0, None),
            ("service", Some("repair"), "repair")
        );
        assert_eq!(
            classify_npc(4, NpcFlag::AUCTIONEER, 0, None),
            ("service", Some("auctioneer"), "auctioneer")
        );
        assert_eq!(
            classify_npc(5, NpcFlag::BANKER, 0, None),
            ("service", Some("banker"), "banker")
        );
        assert_eq!(
            classify_npc(6, NpcFlag::INNKEEPER, 0, None),
            ("service", Some("innkeeper"), "innkeeper")
        );
        assert_eq!(
            classify_npc(7, NpcFlag::STABLEMASTER, 0, None),
            ("service", Some("stable"), "stable")
        );
        assert_eq!(
            classify_npc(8, NpcFlag::BARBER, 0, None),
            ("service", Some("barber"), "barber")
        );
        assert_eq!(
            classify_npc(9, NpcFlag::TRANSMOGRIFIER, 0, None),
            ("service", Some("transmogrifier"), "transmogrifier")
        );
        assert_eq!(
            classify_npc(10, NpcFlag::VENDOR, 0, None),
            ("service", Some("vendor"), "vendor")
        );
        assert_eq!(
            classify_npc(11, NpcFlag::TRAINER, 0, Some("Mage Trainer")),
            ("service", Some("class_trainer"), "class_trainer")
        );
        assert_eq!(
            classify_npc(12, NpcFlag::TRAINER, 0, Some("Blacksmithing")),
            ("service", Some("prof_trainer"), "prof_trainer")
        );
        assert_eq!(classify_npc(13, 0, 1, None), ("elite", None, "elite"));
        assert_eq!(
            classify_npc(14, 0, 2, None),
            ("rare_elite", None, "rare_elite")
        );
        assert_eq!(classify_npc(15, 0, 3, None), ("boss", None, "boss"));
        assert_eq!(classify_npc(16, 0, 4, None), ("rare", None, "rare"));
        assert_eq!(classify_npc(17, 0, 9, None), ("normal", None, "normal"));
    }

    #[test]
    fn decode_base64_handles_padding_ignored_chars_and_errors() {
        assert_eq!(decode_base64("YWJj").expect("abc"), b"abc");
        assert_eq!(decode_base64("YWJj\nZA==").expect("abcd"), b"abcd");
        assert_eq!(decode_base64("YQ==extra").expect("a"), b"a");
        assert_eq!(decode_base64("==!").expect("empty"), b"");
        assert!(decode_base64("é").is_err());
        assert!(decode_base64("A").is_err());
        assert!(decode_base64("AB").is_err());
    }

    #[test]
    fn parse_toc_decodes_dense_arrays_sparse_maps_split_chunks_and_spawns() {
        // Dense 15-item array for NPC 100 (Alliance innkeeper with inline spawn table in field 6).
        let mut dense = vec![0x8F];
        dense.extend_from_slice(&cbor_text("Innkeeper Bob"));
        dense.extend(std::iter::repeat_n(0xF6, 4));
        dense.extend_from_slice(&cbor_uint(0));
        // Field 6: {12: [[50, 25.5], [1], "skip"], "bad": []}
        dense.extend_from_slice(&[0xA2, 12, 0x83, 0x82, 0x18, 50]);
        dense.push(0xFA);
        dense.extend_from_slice(&25.5f32.to_be_bytes());
        dense.extend_from_slice(&[0x81, 1]);
        dense.extend_from_slice(&cbor_text("skip"));
        dense.extend_from_slice(&cbor_text("bad"));
        dense.push(0x80);
        dense.extend(std::iter::repeat_n(0xF6, 5));
        dense.extend_from_slice(&cbor_text("A"));
        dense.extend_from_slice(&cbor_text("Innkeeper"));
        dense.extend_from_slice(&[0x18, 128]);
        let dense_b64 = encode_b64(&dense);
        let mid = dense_b64.len() / 2;

        // Sparse 1-based map for NPC 200 (Horde empty name -> fallback "NPC 200") + separate -7 spawn chunk.
        let mut sparse = vec![0xA3];
        sparse.extend_from_slice(&[1, 0x40]);
        sparse.extend_from_slice(&[13]);
        sparse.extend_from_slice(&cbor_text("H"));
        sparse.extend_from_slice(&[15, 0xF5]);
        let sparse_b64 = encode_b64(&sparse);
        let spawns_b64 = encode_b64(&[0xA1, 1, 0x81, 0x82, 10, 20]);

        // Non-container CBOR entry is skipped cleanly.
        let scalar_b64 = encode_b64(&[0x05]);

        let toc = format!(
            "## Title: Test\r\n\
             ## X-Npc-100-S: ~2~\r\n\
             ## X-Npc-100-S-1: ~{}\r\n\
             ## X-Npc-100-S-0: ~{}\r\n\
             ## X-Npc-200-S: {}\r\n\
             ## X-Npc-200-7-0: {}\r\n\
             ## X-Npc-300-S: {}\r\n\
             ## X-Npc-bad-S: abc\r\n\
             ## X-Npc-400-X: abc\r\n\
             ## X-Npc-400-S-x: abc\r\n\
             ## X-Npc-400-S!abc\r\n",
            &dense_b64[mid..],
            &dense_b64[..mid],
            sparse_b64,
            spawns_b64,
            scalar_b64,
        );

        let (records, spawns) = parse_toc_with_spawns(&toc).expect("parse toc");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].name, "Innkeeper Bob");
        assert_eq!(records[0].faction, "alliance");
        assert_eq!(records[0].service_kind, Some("innkeeper"));
        assert_eq!(spawns[&100], vec![(12, vec![(50.0, 25.5)])]);
        assert_eq!(records[1].name, "NPC 200");
        assert_eq!(records[1].faction, "horde");
        assert_eq!(records[1].npc_flags, 1);
        assert_eq!(spawns[&200], vec![(1, vec![(10.0, 20.0)])]);
        assert_eq!(parse_toc(&toc).expect("parse_toc").len(), 2);

        // Overflowing id and bad CBOR return errors.
        assert!(parse_toc("## X-Npc-9999999999999999999999999999999999999999-S: AA==\n").is_err());
        assert!(parse_toc("## X-Npc-1-S: !!!\n").is_err());
    }
}
