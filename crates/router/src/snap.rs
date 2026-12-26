//! XY snap procedure over an abstract column backend (part 04 section 5.2).
//!
//! Queries a narrow column first, falls back to the caller's radius, halves truncated columns down to
//! [`SNAP_MIN_HALF_YD`], filters out sealed pockets via an escape test, selects the level according to
//! [`SnapRule`] and builds the `TooFar` nearest-distance report when nothing lies within `radius_yd`.

use navmesh::{NavError, WorldPoint};

use crate::oracle::{OracleError, SnapInput, SnapResult, SnapRule, SnappedPoint};

/// Half extent of the initial narrow column snap, in yards.
pub const SNAP_NARROW_HALF_YD: f32 = 0.5;

/// Half extent of the wider nearest-surface search reported on `TooFar`, in yards.
pub const SNAP_NEAREST_SEARCH_YD: f32 = 200.0;

/// Smallest half extent to which a truncated column is halved, in yards.
pub const SNAP_MIN_HALF_YD: f32 = 0.25;

/// Vertical band within which column candidates merge into one level, in yards.
pub const SNAP_LEVEL_BAND_YD: f32 = 3.0;

/// Maximum number of levels retained from a column snap.
pub const SNAP_MAX_LEVELS: usize = 4;

/// Escape-test radius used to reject roofs and sealed pockets, in yards.
pub const ESCAPE_RADIUS_YD: f32 = 60.0;

/// Maximum polygons visited during one escape test.
pub const ESCAPE_MAX_VISITED: usize = 256;

/// Maximum absolute coordinate accepted by I1, in yards.
const MAX_COORDINATE_YD: f64 = 20_000.0;

/// Column-query backend over which [`snap_point`] runs.
///
/// The real implementation is `NavMeshOracle`; unit tests supply a fake column backend without needing
/// to construct `navmesh::Snap` values.
pub trait SnapBackend {
    /// Opaque level handle owned by the backend (for example `navmesh::Snap`).
    type Level: Clone;

    /// Returns one banded column at `(x, y)` with half extent `half_extent_yd`.
    ///
    /// Any missing ADTs meeting the column are loaded before returning; `levels` is already banded by
    /// [`SNAP_LEVEL_BAND_YD`].
    ///
    /// # Errors
    /// [`OracleError`] on deadline expiry, ADT pin-cap overflow or an underlying adapter error.
    fn column(
        &mut self,
        map_id: u32,
        x: f64,
        y: f64,
        half_extent_yd: f32,
    ) -> Result<BackendColumn<Self::Level>, OracleError>;

    /// Returns true when the connected walkable component of `level` escapes a circle of radius
    /// [`ESCAPE_RADIUS_YD`] or holds an off-mesh link.
    ///
    /// # Errors
    /// [`OracleError`] on deadline expiry, ADT pin-cap overflow or an underlying adapter error.
    fn escapes(&mut self, level: &Self::Level) -> Result<bool, OracleError>;

    /// Returns the bias-corrected world point of `level`.
    fn point(&self, level: &Self::Level) -> WorldPoint;

    /// Returns the horizontal distance in yards from the query `(x, y)` to `level`.
    fn moved_yd(&self, level: &Self::Level) -> f32;
}

/// Result of one [`SnapBackend::column`] call.
#[derive(Clone, Debug)]
pub struct BackendColumn<L> {
    /// Banded levels found in the column.
    pub levels: Vec<L>,
    /// True when the column found no candidate polygons.
    pub empty: bool,
    /// True when the column scan hit `SNAP_MAX_POLYS` and is therefore incomplete.
    pub truncated: bool,
    /// True when at least one unloadable ADT was skipped while querying the column.
    pub tiles_missing: bool,
}

/// Validates the coordinates, height and radius of a [`SnapInput`].
///
/// # Errors
/// [`OracleError::Adapter`] with [`NavError::InvalidArgument`] when any coordinate is non-finite or
/// outside `[-20_000, 20_000]`, when `z` is non-finite, or when `radius_yd` is not finite and positive.
fn validate_input(input: &SnapInput) -> Result<(), OracleError> {
    let coords_valid = input.x.is_finite()
        && input.y.is_finite()
        && input.x.abs() <= MAX_COORDINATE_YD
        && input.y.abs() <= MAX_COORDINATE_YD;
    if !coords_valid {
        return Err(OracleError::Adapter(NavError::InvalidArgument(
            "snap coordinates must be finite and within 20000 yd",
        )));
    }
    if let Some(z) = input.z {
        if !z.is_finite() {
            return Err(OracleError::Adapter(NavError::InvalidArgument(
                "snap z must be finite",
            )));
        }
    }
    let radius_valid = input.radius_yd.is_finite() && input.radius_yd > 0.0;
    if !radius_valid {
        return Err(OracleError::Adapter(NavError::InvalidArgument(
            "snap radius_yd must be finite and positive",
        )));
    }
    Ok(())
}

/// Outcome of resolving a column with truncation halving.
struct ResolvedColumn<L> {
    levels: Vec<L>,
    truncated_guessed: bool,
    tiles_missing: bool,
}

/// Queries a column at `initial_extent` and halves the extent while truncated until a complete column
/// is found or the next extent would fall below [`SNAP_MIN_HALF_YD`].
///
/// # Errors
/// Propagates any [`OracleError`] from [`SnapBackend::column`].
fn resolve_column<B: SnapBackend>(
    backend: &mut B,
    map_id: u32,
    x: f64,
    y: f64,
    initial_extent: f32,
) -> Result<ResolvedColumn<B::Level>, OracleError> {
    let mut extent = initial_extent;
    let mut tiles_missing = false;
    let mut smallest_truncated: Option<Vec<B::Level>> = None;

    loop {
        let col = backend.column(map_id, x, y, extent)?;
        tiles_missing |= col.tiles_missing;

        if !col.truncated {
            let is_empty = col.empty || col.levels.is_empty();
            if !is_empty {
                return Ok(ResolvedColumn {
                    levels: col.levels,
                    truncated_guessed: false,
                    tiles_missing,
                });
            }
            if let Some(prev) = smallest_truncated {
                return Ok(ResolvedColumn {
                    levels: prev,
                    truncated_guessed: true,
                    tiles_missing,
                });
            }
            return Ok(ResolvedColumn {
                levels: Vec::new(),
                truncated_guessed: false,
                tiles_missing,
            });
        }

        smallest_truncated = Some(col.levels);
        let next_extent = extent * 0.5;
        if next_extent < SNAP_MIN_HALF_YD {
            return Ok(ResolvedColumn {
                levels: smallest_truncated.unwrap_or_default(),
                truncated_guessed: true,
                tiles_missing,
            });
        }
        extent = next_extent;
    }
}

/// Runs the wide [`SNAP_NEAREST_SEARCH_YD`] search to build a [`SnapResult::TooFar`].
///
/// # Errors
/// Propagates any [`OracleError`] from [`SnapBackend::column`].
fn build_too_far<B: SnapBackend>(
    backend: &mut B,
    input: &SnapInput,
    mut tiles_missing: bool,
) -> Result<SnapResult, OracleError> {
    let col = backend.column(input.map_id, input.x, input.y, SNAP_NEAREST_SEARCH_YD)?;
    tiles_missing |= col.tiles_missing;
    let nearest_yd = col
        .levels
        .iter()
        .map(|lvl| backend.moved_yd(lvl))
        .min_by(f32::total_cmp);
    Ok(SnapResult::TooFar {
        nearest_yd,
        tiles_missing,
    })
}

/// Retained levels within `radius_yd` and the subset that passed the escape test.
struct TestedLevels<L> {
    all: Vec<L>,
    escaping: Vec<L>,
}

/// Filters `levels` to `radius_yd`, keeps at most [`SNAP_MAX_LEVELS`] closest (ties to higher `z`),
/// and runs the escape test on each retained level.
///
/// # Errors
/// Propagates any [`OracleError`] from [`SnapBackend::escapes`].
fn select_and_test_levels<B: SnapBackend>(
    backend: &mut B,
    mut levels: Vec<B::Level>,
    radius_yd: f32,
) -> Result<TestedLevels<B::Level>, OracleError> {
    // Drop polygons outside the horizontal radius_yd circle (caught only by square AABB overlap)
    // so they cannot shadow closer walkable levels.
    levels.retain(|lvl| backend.moved_yd(lvl) <= radius_yd);
    if levels.is_empty() {
        return Ok(TestedLevels {
            all: Vec::new(),
            escaping: Vec::new(),
        });
    }

    // Step 3: keep at most SNAP_MAX_LEVELS with smallest moved_yd, ties to the higher level.
    levels.sort_by(|a, b| {
        backend
            .moved_yd(a)
            .total_cmp(&backend.moved_yd(b))
            .then_with(|| backend.point(b).z.total_cmp(&backend.point(a).z))
    });
    levels.truncate(SNAP_MAX_LEVELS);

    // Step 4: drop sealed pockets unless every level is closed.
    let mut escaping = Vec::with_capacity(levels.len());
    for level in &levels {
        if backend.escapes(level)? {
            escaping.push(level.clone());
        }
    }
    Ok(TestedLevels {
        all: levels,
        escaping,
    })
}

/// Executes the full XY snap procedure (part 04 section 5.2) over `backend`.
///
/// On [`SnapResult::Snapped`], returns `Some(chosen_level)` so the caller can register its opaque
/// handle and store the backend level; `SnappedPoint::handle` is initialized to `0`.
///
/// # Errors
/// [`OracleError`] on invalid coordinates/radius, deadline expiry, ADT pin-cap overflow or adapter
/// failure.
pub fn snap_point<B: SnapBackend>(
    backend: &mut B,
    input: &SnapInput,
) -> Result<(SnapResult, Option<B::Level>), OracleError> {
    validate_input(input)?;

    // Step 1 & 2: narrow column first, then wide column if narrow found no candidate within
    // radius_yd (polygon AABB overlap in the narrow box can return a distant polygon).
    let narrow = resolve_column(backend, input.map_id, input.x, input.y, SNAP_NARROW_HALF_YD)?;
    let mut tiles_missing = narrow.tiles_missing;
    let narrow_has_within_radius = narrow
        .levels
        .iter()
        .any(|lvl| backend.moved_yd(lvl) <= input.radius_yd);
    let (levels, mut truncated_guessed) = if narrow_has_within_radius {
        (narrow.levels, narrow.truncated_guessed)
    } else {
        let wide = resolve_column(backend, input.map_id, input.x, input.y, input.radius_yd)?;
        tiles_missing |= wide.tiles_missing;
        (wide.levels, wide.truncated_guessed)
    };

    let tested = select_and_test_levels(backend, levels, input.radius_yd)?;
    if tested.all.is_empty() {
        let too_far = build_too_far(backend, input, tiles_missing)?;
        return Ok((too_far, None));
    }

    // If the narrow column only hit sealed pockets (for example a counter, roof or lift pillar),
    // widen to input.radius_yd and prefer escaping levels before falling back to the sealed ones.
    let mut kept = if tested.escaping.is_empty() {
        if narrow_has_within_radius && input.radius_yd > SNAP_NARROW_HALF_YD {
            let wide = resolve_column(backend, input.map_id, input.x, input.y, input.radius_yd)?;
            tiles_missing |= wide.tiles_missing;
            let wide_tested = select_and_test_levels(backend, wide.levels, input.radius_yd)?;
            if wide_tested.escaping.is_empty() {
                tested.all
            } else {
                truncated_guessed = wide.truncated_guessed;
                wide_tested.escaping
            }
        } else {
            tested.all
        }
    } else {
        tested.escaping
    };

    // Order kept levels highest first for level selection and alternatives.
    kept.sort_by(|a, b| backend.point(b).z.total_cmp(&backend.point(a).z));

    // Step 5: choose the level.
    let chosen_idx = if let Some(target_z) = input.z {
        let mut best_idx = 0_usize;
        let mut best_dist_sq = f64::INFINITY;
        for (idx, level) in kept.iter().enumerate() {
            let pt = backend.point(level);
            let dx = f64::from(pt.x) - input.x;
            let dy = f64::from(pt.y) - input.y;
            let dz = f64::from(pt.z) - f64::from(target_z);
            let dist_sq = dx * dx + dy * dy + dz * dz;
            if dist_sq < best_dist_sq {
                best_dist_sq = dist_sq;
                best_idx = idx;
            }
        }
        best_idx
    } else if input.rule == SnapRule::Bind {
        kept.len() - 1
    } else {
        0
    };

    let chosen = kept[chosen_idx].clone();
    let moved_yd = backend.moved_yd(&chosen);

    // Step 6: distance check against radius_yd.
    if moved_yd > input.radius_yd {
        let too_far = build_too_far(backend, input, tiles_missing)?;
        return Ok((too_far, None));
    }

    let level_guessed = (input.z.is_none() && kept.len() > 1) || truncated_guessed;

    // Step 8: alternatives (the other kept levels, at most SNAP_MAX_LEVELS - 1, highest first).
    let alternatives: Vec<WorldPoint> = kept
        .iter()
        .enumerate()
        .filter(|&(idx, _)| idx != chosen_idx)
        .map(|(_, lvl)| backend.point(lvl))
        .collect();

    let result = SnapResult::Snapped {
        at: SnappedPoint {
            map_id: input.map_id,
            point: backend.point(&chosen),
            handle: 0,
        },
        moved_yd,
        level_guessed,
        alternatives,
        tiles_missing,
    };
    Ok((result, Some(chosen)))
}
