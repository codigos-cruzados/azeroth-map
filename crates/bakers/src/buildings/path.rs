//! Path keyword filter that tells vegetation from props among the M2 models with alpha textures.
//!
//! Alpha textures are common on lamps, banners and fences, so the filter reads the path before the model is used. The
//! negative list wins over the positive list.

/// Path fragments that identify vegetation.
pub const FOLIAGE_PATH_KEYWORDS: &[&str] = &[
    "tree", "bush", "shrub", "fern", "leaves", "leaf", "canopy", "pine", "oak", "palm", "willow",
    "vine", "hedge", "topiary", "cactus", "bamboo",
];

/// Path fragments that identify props even when their textures use alpha (lamp glass, banners, and so on).
pub const NON_FOLIAGE_PATH_KEYWORDS: &[&str] = &[
    "lamp",
    "light",
    "banner",
    "flag",
    "sign",
    "crate",
    "barrel",
    "fence",
    "post",
    "chain",
    "rope",
    "wheel",
    "cart",
    "tent",
    "rug",
    "curtain",
    "torch",
    "brazier",
    "candle",
    "window",
    "door",
    "gate",
    "bridge",
    "stump",
    "fallenlog",
    "reed",
    "cattail",
    "grass",
    "flower",
    "mushroom",
];

/// Tells whether a model path looks like vegetation rather than a prop.
///
/// The path is lowercased and its backslashes become slashes. An empty path is not vegetation. A path that contains a
/// negative keyword is a prop, even when it also contains a positive one.
///
/// # Arguments
///
/// * `path` - Client path of the model.
///
/// # Returns
///
/// True for trees, bushes, ferns, flowers, grass and similar vegetation.
#[must_use]
pub fn is_foliage_path(path: &str) -> bool {
    let lowered = path.to_lowercase().replace('\\', "/");
    if lowered.is_empty() {
        return false;
    }
    if NON_FOLIAGE_PATH_KEYWORDS
        .iter()
        .any(|keyword| lowered.contains(keyword))
    {
        return false;
    }
    FOLIAGE_PATH_KEYWORDS
        .iter()
        .any(|keyword| lowered.contains(keyword))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foliage_path_filter_handles_positive_negative_and_empty() {
        assert!(is_foliage_path("World\\Azeroth\\Elwynn\\PineTree01.m2"));
        assert!(!is_foliage_path("World/Props/TreeLamp.m2"));
        assert!(!is_foliage_path("World/Props/Grass.m2"));
        assert!(!is_foliage_path(""));
        assert!(!is_foliage_path("World/Props/Boulder.m2"));
    }
}
