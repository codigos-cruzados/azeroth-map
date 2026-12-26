//! Matrix helpers of the bake camera: products, the OpenGL-to-WebGPU depth remap and the column-major uniform layout.
//!
//! The octahedral view math (`hemi_decode`, `card_basis`, `look_at`, `ortho`) lives in
//! `bakers::foliage::impostor_math`. This module only combines those results the way the Python baker does.

/// A 4x4 matrix stored row-major, the convention of the `bakers` math functions.
pub type Mat4 = [[f64; 4]; 4];

/// Multiplies two 4x4 matrices (`a @ b` in `NumPy` terms).
///
/// # Arguments
///
/// * `a` - Left factor.
/// * `b` - Right factor.
///
/// # Returns
///
/// The product `a * b`, row-major.
#[must_use]
pub fn mat4_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0f64; 4]; 4];
    for (row, out_row) in out.iter_mut().enumerate() {
        for (column, cell) in out_row.iter_mut().enumerate() {
            *cell = (0..4).map(|k| a[row][k] * b[k][column]).sum();
        }
    }
    out
}

/// Remaps an OpenGL projection (clip z in `[-1, 1]`) to WebGPU clip space (z in `[0, 1]`).
///
/// The remap `z' = (z + w) / 2` is applied as a row operation on the projection, so the depth order is unchanged.
///
/// # Arguments
///
/// * `projection` - The OpenGL-convention projection, row-major.
///
/// # Returns
///
/// The projection for WebGPU, row-major.
#[must_use]
pub fn gl_to_wgpu_depth(projection: &Mat4) -> Mat4 {
    let remap: Mat4 = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 0.5, 0.5],
        [0.0, 0.0, 0.0, 1.0],
    ];
    mat4_mul(&remap, projection)
}

/// Flattens a row-major matrix into the column-major `f32` layout of a WGSL `mat4x4<f32>` uniform.
///
/// This equals the Python `np.asarray(mvp.T, dtype="f4")` bytes that moderngl uploads.
///
/// # Arguments
///
/// * `matrix` - The row-major matrix.
///
/// # Returns
///
/// Sixteen `f32` values, column by column.
#[must_use]
pub fn to_column_major(matrix: &Mat4) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for column in 0..4 {
        for row in 0..4 {
            out[column * 4 + row] = matrix[row][column] as f32;
        }
    }
    out
}
