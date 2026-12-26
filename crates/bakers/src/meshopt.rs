//! Pure meshoptimizer v0 vertex buffer and v1 index buffer codecs.
//!
//! Implements the wire formats of `meshoptimizer` (`vertexcodec.cpp` version 0 and `indexcodec.cpp` version 1) with
//! zero `unsafe` code and deterministic output:
//! - Vertex buffers open with header byte `0xa0`, encode per-block transposed byte-channel deltas using zigzag and
//!   2-bit/4-bit/8-bit/zero 16-byte groups, and end with the `vertex_size`-byte initial vertex tail.
//! - Index buffers open with header byte `0xe1`, followed by one code byte per triangle, the auxiliary/varint data
//!   stream, and the 16-byte `codeaux` lookup table.

use crate::error::EncodeError;

/// Header byte of a meshoptimizer v0 vertex buffer (`0xa0 | 0`).
pub const VERTEX_HEADER_V0: u8 = 0xa0;

/// Header byte of a meshoptimizer v1 index buffer (`0xe0 | 1`).
pub const INDEX_HEADER_V1: u8 = 0xe1;

/// Maximum vertex byte stride accepted by the meshoptimizer vertex codec.
pub const MAX_VERTEX_STRIDE: usize = 256;

/// Target uncompressed block size in bytes for the vertex codec.
const VERTEX_BLOCK_SIZE_BYTES: usize = 8192;

/// Maximum vertices per vertex codec block.
const VERTEX_BLOCK_MAX_SIZE: usize = 256;

/// Number of byte samples in one vertex codec bit-packed group.
const BYTE_GROUP_SIZE: usize = 16;

/// Length of the `codeaux` lookup table appended to a meshoptimizer v1 index buffer.
const CODEAUX_TABLE_LEN: usize = 16;

/// Standard meshoptimizer `kCodeAuxEncodingTable` for v1 index buffers.
///
/// Entries `0..14` hold the 14 most frequent `(feb << 4) | fec` pairs; entries `14..16` are zero because codes `0xfe`
/// and `0xff` read `codeaux` from the auxiliary data stream instead.
pub const CODEAUX_ENCODING_TABLE: [u8; CODEAUX_TABLE_LEN] = [
    0x00, 0x76, 0x87, 0x56, 0x67, 0x78, 0xa9, 0x86, 0x65, 0x89, 0x68, 0x98, 0x01, 0x69, 0x00, 0x00,
];

/// Returns the vertex block size used by the meshoptimizer v0 vertex codec for a given stride.
///
/// # Arguments
///
/// * `vertex_size` - Vertex stride in bytes (non-zero, at most 256, multiple of 4).
///
/// # Returns
///
/// Number of vertices per block (a positive multiple of 16, at most 256).
#[must_use]
pub fn vertex_block_size(vertex_size: usize) -> usize {
    let raw = (VERTEX_BLOCK_SIZE_BYTES / vertex_size) & !15;
    raw.min(VERTEX_BLOCK_MAX_SIZE)
}

/// Validates vertex stride and buffer length for vertex encoding or decoding.
///
/// # Arguments
///
/// * `vertex_count` - Number of vertices.
/// * `vertex_size` - Vertex stride in bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `vertex_size` is zero, above [`MAX_VERTEX_STRIDE`], not a multiple of 4,
/// or when `vertex_count * vertex_size` overflows `usize`.
fn validate_vertex_layout(vertex_count: usize, vertex_size: usize) -> Result<usize, EncodeError> {
    if vertex_size == 0 || vertex_size > MAX_VERTEX_STRIDE || !vertex_size.is_multiple_of(4) {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt vertex stride must be in 4..={MAX_VERTEX_STRIDE} and a multiple of 4, got {vertex_size}"
        )));
    }
    vertex_count.checked_mul(vertex_size).ok_or_else(|| {
        EncodeError::InvalidInput("meshopt vertex buffer size overflows usize".to_owned())
    })
}

/// Zigzag-encodes a signed byte delta stored as `u8`.
///
/// Maps `0 -> 0`, `-1 -> 1`, `+1 -> 2`, `-2 -> 3`, ..., `-128 -> 255`.
///
/// # Arguments
///
/// * `delta` - Wrapping byte difference `current.wrapping_sub(previous)`.
///
/// # Returns
///
/// The unsigned zigzag byte.
#[inline]
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "zigzag bit-twiddling reinterprets u8/i8 sign bit"
)]
fn zigzag_u8(delta: u8) -> u8 {
    let signed = delta as i8;
    let shifted = delta << 1;
    let sign_mask = (signed >> 7) as u8;
    shifted ^ sign_mask
}

/// Decodes a zigzag-encoded byte back to its wrapping byte delta.
///
/// # Arguments
///
/// * `encoded` - The unsigned zigzag byte.
///
/// # Returns
///
/// The original wrapping byte difference.
#[inline]
fn unzigzag_u8(encoded: u8) -> u8 {
    (encoded >> 1) ^ 0_u8.wrapping_sub(encoded & 1)
}

/// Zigzag-encodes a signed 32-bit delta stored as `u32`.
///
/// # Arguments
///
/// * `delta` - Wrapping 32-bit difference `current.wrapping_sub(previous)`.
///
/// # Returns
///
/// The unsigned zigzag integer.
#[inline]
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "zigzag bit-twiddling reinterprets u32/i32 sign bit"
)]
fn zigzag_u32(delta: u32) -> u32 {
    let signed = delta as i32;
    let shifted = delta << 1;
    let sign_mask = (signed >> 31) as u32;
    shifted ^ sign_mask
}

/// Decodes a zigzag-encoded `u32` back to its wrapping difference.
///
/// # Arguments
///
/// * `encoded` - The unsigned zigzag integer.
///
/// # Returns
///
/// The original wrapping 32-bit difference.
#[inline]
fn unzigzag_u32(encoded: u32) -> u32 {
    (encoded >> 1) ^ 0_u32.wrapping_sub(encoded & 1)
}

/// Encodes one 16-byte group of zigzagged deltas at the narrowest bit width (`0`, `2`, `4`, or `8` bits).
///
/// # Arguments
///
/// * `group` - Exactly 16 zigzagged delta bytes.
/// * `out` - Output stream receiving the packed payload bytes.
///
/// # Returns
///
/// The 2-bit width code (`0`, `1`, `2`, or `3`).
fn encode_bytes_group(group: &[u8; BYTE_GROUP_SIZE], out: &mut Vec<u8>) -> u8 {
    let max_val = group.iter().copied().max().unwrap_or(0);
    if max_val == 0 {
        return 0;
    }
    if max_val < 4 {
        for chunk in group.chunks_exact(4) {
            out.push((chunk[0] << 6) | (chunk[1] << 4) | (chunk[2] << 2) | chunk[3]);
        }
        return 1;
    }
    if max_val < 16 {
        for chunk in group.chunks_exact(2) {
            out.push((chunk[0] << 4) | chunk[1]);
        }
        return 2;
    }
    out.extend_from_slice(group);
    3
}

/// Decodes one 16-byte group of zigzagged deltas from `input` at the given 2-bit width code.
///
/// # Arguments
///
/// * `input` - Remaining encoded stream; advanced past the consumed bytes.
/// * `bits_code` - The 2-bit width code (`0`, `1`, `2`, or `3`).
/// * `dest` - Destination slice of 16 bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `input` does not hold enough bytes for `bits_code`.
fn decode_bytes_group(
    input: &mut &[u8],
    bits_code: u8,
    dest: &mut [u8; BYTE_GROUP_SIZE],
) -> Result<(), EncodeError> {
    match bits_code {
        0 => {
            dest.fill(0);
            Ok(())
        }
        1 => {
            if input.len() < 4 {
                return Err(EncodeError::InvalidInput(
                    "truncated 2-bit group in meshopt vertex stream".to_owned(),
                ));
            }
            let (packed, rest) = input.split_at(4);
            *input = rest;
            for (idx, &byte) in packed.iter().enumerate() {
                let base = idx * 4;
                dest[base] = (byte >> 6) & 3;
                dest[base + 1] = (byte >> 4) & 3;
                dest[base + 2] = (byte >> 2) & 3;
                dest[base + 3] = byte & 3;
            }
            Ok(())
        }
        2 => {
            if input.len() < 8 {
                return Err(EncodeError::InvalidInput(
                    "truncated 4-bit group in meshopt vertex stream".to_owned(),
                ));
            }
            let (packed, rest) = input.split_at(8);
            *input = rest;
            for (idx, &byte) in packed.iter().enumerate() {
                let base = idx * 2;
                dest[base] = (byte >> 4) & 15;
                dest[base + 1] = byte & 15;
            }
            Ok(())
        }
        _ => {
            if input.len() < BYTE_GROUP_SIZE {
                return Err(EncodeError::InvalidInput(
                    "truncated 8-bit group in meshopt vertex stream".to_owned(),
                ));
            }
            let (packed, rest) = input.split_at(BYTE_GROUP_SIZE);
            *input = rest;
            dest.copy_from_slice(packed);
            Ok(())
        }
    }
}

/// Encodes one transposed byte channel of a vertex block.
///
/// # Arguments
///
/// * `buffer` - Zigzagged deltas, whose length is a positive multiple of 16.
/// * `out` - Output stream receiving the channel header followed by group payloads.
fn encode_bytes(buffer: &[u8], out: &mut Vec<u8>) {
    let group_count = buffer.len() / BYTE_GROUP_SIZE;
    let header_size = group_count.div_ceil(4);
    let header_start = out.len();
    out.resize(header_start + header_size, 0);

    for group_idx in 0..group_count {
        let slice = &buffer[group_idx * BYTE_GROUP_SIZE..(group_idx + 1) * BYTE_GROUP_SIZE];
        let mut group = [0_u8; BYTE_GROUP_SIZE];
        group.copy_from_slice(slice);
        let bits_code = encode_bytes_group(&group, out);
        out[header_start + group_idx / 4] |= bits_code << ((group_idx % 4) * 2);
    }
}

/// Decodes one transposed byte channel of a vertex block.
///
/// # Arguments
///
/// * `input` - Remaining encoded stream; advanced past the channel.
/// * `buffer` - Destination buffer whose length is a positive multiple of 16.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `input` is truncated.
fn decode_bytes(input: &mut &[u8], buffer: &mut [u8]) -> Result<(), EncodeError> {
    let group_count = buffer.len() / BYTE_GROUP_SIZE;
    let header_size = group_count.div_ceil(4);
    if input.len() < header_size {
        return Err(EncodeError::InvalidInput(
            "truncated channel header in meshopt vertex stream".to_owned(),
        ));
    }
    let (header, rest) = input.split_at(header_size);
    *input = rest;

    for group_idx in 0..group_count {
        let bits_code = (header[group_idx / 4] >> ((group_idx % 4) * 2)) & 3;
        let mut group = [0_u8; BYTE_GROUP_SIZE];
        decode_bytes_group(input, bits_code, &mut group)?;
        buffer[group_idx * BYTE_GROUP_SIZE..(group_idx + 1) * BYTE_GROUP_SIZE]
            .copy_from_slice(&group);
    }
    Ok(())
}

/// Encodes a vertex buffer using the standard meshoptimizer v0 format (`0xa0`).
///
/// # Arguments
///
/// * `vertices` - Raw interleaved vertex bytes (`vertex_count * vertex_size` bytes).
/// * `vertex_count` - Number of vertices in `vertices`.
/// * `vertex_size` - Byte stride of one vertex (multiple of 4, in `4..=256`).
///
/// # Returns
///
/// The compressed meshoptimizer v0 vertex stream.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `vertex_size` is invalid or `vertices.len()` does not equal
/// `vertex_count * vertex_size`.
pub fn encode_vertex_buffer(
    vertices: &[u8],
    vertex_count: usize,
    vertex_size: usize,
) -> Result<Vec<u8>, EncodeError> {
    let expected_len = validate_vertex_layout(vertex_count, vertex_size)?;
    if vertices.len() != expected_len {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt vertex input has {} bytes, expected {expected_len} for {vertex_count}x{vertex_size}",
            vertices.len()
        )));
    }

    let mut out = Vec::with_capacity(1 + expected_len + vertex_size);
    out.push(VERTEX_HEADER_V0);

    let mut first_vertex = [0_u8; MAX_VERTEX_STRIDE];
    if vertex_count > 0 {
        first_vertex[..vertex_size].copy_from_slice(&vertices[..vertex_size]);
    }
    let mut last_vertex = first_vertex;
    let block_size = vertex_block_size(vertex_size);
    let mut channel_buf = vec![0_u8; block_size];

    let mut offset = 0_usize;
    while offset < vertex_count {
        let count = (vertex_count - offset).min(block_size);
        let aligned = (count + 15) & !15;
        let block = &vertices[offset * vertex_size..(offset + count) * vertex_size];

        for channel in 0..vertex_size {
            let mut prev = last_vertex[channel];
            for idx in 0..count {
                let current = block[idx * vertex_size + channel];
                channel_buf[idx] = zigzag_u8(current.wrapping_sub(prev));
                prev = current;
            }
            for slot in &mut channel_buf[count..aligned] {
                *slot = 0;
            }
            encode_bytes(&channel_buf[..aligned], &mut out);
            last_vertex[channel] = prev;
        }
        offset += count;
    }

    out.extend_from_slice(&first_vertex[..vertex_size]);
    Ok(out)
}

/// Decodes a standard meshoptimizer v0 vertex buffer (`0xa0`).
///
/// # Arguments
///
/// * `encoded` - Compressed meshoptimizer v0 vertex stream.
/// * `vertex_count` - Expected number of vertices.
/// * `vertex_size` - Byte stride of one vertex (multiple of 4, in `4..=256`).
///
/// # Returns
///
/// The decoded interleaved vertex bytes (`vertex_count * vertex_size` bytes).
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the header is not `0xa0`, the stream is truncated, has trailing bytes, or
/// the layout arguments are invalid.
pub fn decode_vertex_buffer(
    encoded: &[u8],
    vertex_count: usize,
    vertex_size: usize,
) -> Result<Vec<u8>, EncodeError> {
    let expected_len = validate_vertex_layout(vertex_count, vertex_size)?;
    if encoded.len() < 1 + vertex_size {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt vertex stream is too short: {} bytes (need at least {})",
            encoded.len(),
            1 + vertex_size
        )));
    }
    if encoded[0] != VERTEX_HEADER_V0 {
        return Err(EncodeError::InvalidInput(format!(
            "unsupported meshopt vertex header 0x{:02x}, expected 0x{:02x}",
            encoded[0], VERTEX_HEADER_V0
        )));
    }

    let tail_start = encoded.len() - vertex_size;
    let mut last_vertex = [0_u8; MAX_VERTEX_STRIDE];
    last_vertex[..vertex_size].copy_from_slice(&encoded[tail_start..]);

    let mut payload = &encoded[1..tail_start];
    let mut out = vec![0_u8; expected_len];
    let block_size = vertex_block_size(vertex_size);
    let mut channel_buf = vec![0_u8; block_size];

    let mut offset = 0_usize;
    while offset < vertex_count {
        let count = (vertex_count - offset).min(block_size);
        let aligned = (count + 15) & !15;
        let block = &mut out[offset * vertex_size..(offset + count) * vertex_size];

        for channel in 0..vertex_size {
            decode_bytes(&mut payload, &mut channel_buf[..aligned])?;
            let mut prev = last_vertex[channel];
            for idx in 0..count {
                let value = prev.wrapping_add(unzigzag_u8(channel_buf[idx]));
                block[idx * vertex_size + channel] = value;
                prev = value;
            }
            last_vertex[channel] = prev;
        }
        offset += count;
    }

    if !payload.is_empty() {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt vertex stream has {} trailing bytes",
            payload.len()
        )));
    }
    Ok(out)
}

/// Writes an unsigned 32-bit integer as LEB128 varint bytes.
///
/// # Arguments
///
/// * `value` - Value to encode.
/// * `out` - Destination byte buffer.
fn encode_varint(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Reads an unsigned 32-bit LEB128 varint from `input`.
///
/// # Arguments
///
/// * `input` - Remaining byte slice; advanced past the varint.
///
/// # Returns
///
/// The decoded `u32`.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] on truncation or a varint exceeding 5 bytes.
fn decode_varint(input: &mut &[u8]) -> Result<u32, EncodeError> {
    let mut value = 0_u32;
    let mut shift = 0_u32;
    for _ in 0..5 {
        let Some((&byte, rest)) = input.split_first() else {
            return Err(EncodeError::InvalidInput(
                "truncated varint in meshopt index stream".to_owned(),
            ));
        };
        *input = rest;
        value |= u32::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
    Err(EncodeError::InvalidInput(
        "varint overflow in meshopt index stream".to_owned(),
    ))
}

/// Encodes an index delta relative to `last` as a zigzagged LEB128 varint.
///
/// # Arguments
///
/// * `index` - Vertex index to encode.
/// * `last` - Previously encoded non-sequential index.
/// * `out` - Auxiliary data stream.
fn encode_index_delta(index: u32, last: u32, out: &mut Vec<u8>) {
    encode_varint(zigzag_u32(index.wrapping_sub(last)), out);
}

/// Decodes a zigzagged LEB128 index delta relative to `last`.
///
/// # Arguments
///
/// * `input` - Remaining auxiliary data stream.
/// * `last` - Previously decoded non-sequential index.
///
/// # Returns
///
/// The decoded vertex index.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the varint is malformed.
fn decode_index_delta(input: &mut &[u8], last: u32) -> Result<u32, EncodeError> {
    let raw = decode_varint(input)?;
    Ok(last.wrapping_add(unzigzag_u32(raw)))
}

/// Pushes an opposite half-edge `(a, b)` into the 16-entry edge FIFO.
fn push_edge_fifo(fifo: &mut [(u32, u32); 16], offset: &mut usize, a: u32, b: u32) {
    fifo[*offset] = (a, b);
    *offset = (*offset + 1) & 15;
}

/// Finds the age (`0..15`) of an edge `(a, b)` in the 16-entry edge FIFO.
fn find_edge_fifo(fifo: &[(u32, u32); 16], offset: usize, a: u32, b: u32) -> Option<usize> {
    (0..15).find(|&age| fifo[offset.wrapping_sub(1 + age) & 15] == (a, b))
}

/// Pushes a vertex index into the 16-entry vertex FIFO.
fn push_vertex_fifo(fifo: &mut [u32; 16], offset: &mut usize, vertex: u32) {
    fifo[*offset] = vertex;
    *offset = (*offset + 1) & 15;
}

/// Finds a vertex index in the `max_age` most recent slots of the vertex FIFO, returning `1..=max_age`.
fn find_vertex_fifo(fifo: &[u32; 16], offset: usize, vertex: u32, max_age: u8) -> Option<u8> {
    (1_u8..=max_age).find(|&age| fifo[offset.wrapping_sub(1 + usize::from(age)) & 15] == vertex)
}

/// Finds the rotated winding of triangle `(a, b, c)` that matches the edge FIFO, if any.
fn match_triangle_edge(
    fifo: &[(u32, u32); 16],
    offset: usize,
    a: u32,
    b: u32,
    c: u32,
) -> Option<(usize, u32, u32, u32)> {
    if let Some(age) = find_edge_fifo(fifo, offset, a, b) {
        return Some((age, a, b, c));
    }
    if let Some(age) = find_edge_fifo(fifo, offset, b, c) {
        return Some((age, b, c, a));
    }
    if let Some(age) = find_edge_fifo(fifo, offset, c, a) {
        return Some((age, c, a, b));
    }
    None
}

/// Rotates a triangle so that `next` (if present among its corners) is placed first.
fn rotate_for_next(a: u32, b: u32, c: u32, next: u32) -> (u32, u32, u32) {
    if a == next {
        (a, b, c)
    } else if b == next {
        (b, c, a)
    } else if c == next {
        (c, a, b)
    } else {
        (a, b, c)
    }
}

/// Encodes one triangle's third vertex `c` after an edge hit, returning its 4-bit `fec` code.
fn encode_edge_third_vertex(
    c: u32,
    vertex_fifo: &mut [u32; 16],
    vertex_fifo_offset: &mut usize,
    next: &mut u32,
    last: &mut u32,
    data: &mut Vec<u8>,
) -> u8 {
    if c == *next {
        *next += 1;
        push_vertex_fifo(vertex_fifo, vertex_fifo_offset, c);
        0
    } else if let Some(age) = find_vertex_fifo(vertex_fifo, *vertex_fifo_offset, c, 12) {
        age
    } else if c == last.wrapping_add(1) {
        *last = c;
        push_vertex_fifo(vertex_fifo, vertex_fifo_offset, c);
        13
    } else if c == last.wrapping_sub(1) {
        *last = c;
        push_vertex_fifo(vertex_fifo, vertex_fifo_offset, c);
        14
    } else {
        encode_index_delta(c, *last, data);
        *last = c;
        push_vertex_fifo(vertex_fifo, vertex_fifo_offset, c);
        15
    }
}

/// Classifies one vertex (`b` or `c`) in a restart triangle, updating `next`/`last` and emitting varints if needed.
fn encode_restart_corner(
    vertex: u32,
    vertex_fifo: &[u32; 16],
    vertex_fifo_offset: usize,
    next: &mut u32,
    last: &mut u32,
    data: &mut Vec<u8>,
) -> u8 {
    if vertex == *next {
        *next += 1;
        0
    } else if let Some(age) = find_vertex_fifo(vertex_fifo, vertex_fifo_offset, vertex, 14) {
        age
    } else {
        encode_index_delta(vertex, *last, data);
        *last = vertex;
        15
    }
}

/// Encodes a triangle index buffer using the standard meshoptimizer v1 format (`0xe1`).
///
/// # Arguments
///
/// * `indices` - Triangle vertex indices; its length must be a multiple of 3.
///
/// # Returns
///
/// The compressed meshoptimizer v1 index stream.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `indices.len()` is not a multiple of 3.
pub fn encode_index_buffer(indices: &[u32]) -> Result<Vec<u8>, EncodeError> {
    if !indices.len().is_multiple_of(3) {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt index count must be a multiple of 3, got {}",
            indices.len()
        )));
    }

    let tri_count = indices.len() / 3;
    let mut codes = Vec::with_capacity(tri_count);
    let mut data = Vec::new();
    let mut edge_fifo = [(u32::MAX, u32::MAX); 16];
    let mut edge_fifo_offset = 0_usize;
    let mut vertex_fifo = [u32::MAX; 16];
    let mut vertex_fifo_offset = 0_usize;
    let mut next = 0_u32;
    let mut last = 0_u32;

    for tri in indices.chunks_exact(3) {
        let (a0, b0, c0) = (tri[0], tri[1], tri[2]);
        if let Some((edge_age, a, b, c)) =
            match_triangle_edge(&edge_fifo, edge_fifo_offset, a0, b0, c0)
        {
            let fec = encode_edge_third_vertex(
                c,
                &mut vertex_fifo,
                &mut vertex_fifo_offset,
                &mut next,
                &mut last,
                &mut data,
            );
            let age_nibble = u8::try_from(edge_age).unwrap_or(0);
            codes.push((age_nibble << 4) | fec);
            push_edge_fifo(&mut edge_fifo, &mut edge_fifo_offset, c, b);
            push_edge_fifo(&mut edge_fifo, &mut edge_fifo_offset, a, c);
            continue;
        }

        let (a, b, c) = rotate_for_next(a0, b0, c0, next);
        let fea = if a == next {
            next += 1;
            0_u8
        } else {
            15_u8
        };

        let mut pending_data = Vec::new();
        if fea == 15 {
            encode_index_delta(a, last, &mut pending_data);
            last = a;
        }
        let a_data_len = pending_data.len();
        let next_before_bc = next;
        let last_before_bc = last;
        let mut feb = encode_restart_corner(
            b,
            &vertex_fifo,
            vertex_fifo_offset,
            &mut next,
            &mut last,
            &mut pending_data,
        );
        let mut fec = encode_restart_corner(
            c,
            &vertex_fifo,
            vertex_fifo_offset,
            &mut next,
            &mut last,
            &mut pending_data,
        );
        // `0xff 0x00` is reserved for `next = 0` reset in the decoder; encode b/c as deltas instead.
        if fea == 15 && feb == 0 && fec == 0 {
            next = next_before_bc;
            last = last_before_bc;
            pending_data.truncate(a_data_len);
            feb = 15;
            fec = 15;
            encode_index_delta(b, last, &mut pending_data);
            last = b;
            encode_index_delta(c, last, &mut pending_data);
            last = c;
        }
        let codeaux = (feb << 4) | fec;

        if fea == 0 {
            if let Some(table_idx) = CODEAUX_ENCODING_TABLE[..14]
                .iter()
                .position(|&entry| entry == codeaux)
            {
                let idx_byte = u8::try_from(table_idx).unwrap_or(0);
                codes.push(0xf0 | idx_byte);
            } else {
                codes.push(0xfe);
                data.push(codeaux);
            }
        } else {
            codes.push(0xff);
            data.push(codeaux);
        }
        data.extend_from_slice(&pending_data);

        push_vertex_fifo(&mut vertex_fifo, &mut vertex_fifo_offset, a);
        if feb == 0 || feb == 15 {
            push_vertex_fifo(&mut vertex_fifo, &mut vertex_fifo_offset, b);
        }
        if fec == 0 || fec == 15 {
            push_vertex_fifo(&mut vertex_fifo, &mut vertex_fifo_offset, c);
        }
        push_edge_fifo(&mut edge_fifo, &mut edge_fifo_offset, b, a);
        push_edge_fifo(&mut edge_fifo, &mut edge_fifo_offset, c, b);
        push_edge_fifo(&mut edge_fifo, &mut edge_fifo_offset, a, c);
    }

    let mut out = Vec::with_capacity(1 + codes.len() + data.len() + CODEAUX_TABLE_LEN);
    out.push(INDEX_HEADER_V1);
    out.extend_from_slice(&codes);
    out.extend_from_slice(&data);
    out.extend_from_slice(&CODEAUX_ENCODING_TABLE);
    Ok(out)
}

/// Decodes one vertex (`b` or `c`) from a restart triangle using its 4-bit `feb`/`fec` code.
fn decode_restart_corner(
    code_nibble: u8,
    vertex_fifo: &[u32; 16],
    vertex_fifo_offset: usize,
    next: &mut u32,
    last: &mut u32,
    data: &mut &[u8],
) -> Result<u32, EncodeError> {
    if code_nibble == 0 {
        let v = *next;
        *next += 1;
        Ok(v)
    } else if code_nibble < 15 {
        Ok(vertex_fifo[vertex_fifo_offset.wrapping_sub(1 + usize::from(code_nibble)) & 15])
    } else {
        let v = decode_index_delta(data, *last)?;
        *last = v;
        Ok(v)
    }
}

/// Mutable FIFO and watermark state used while decoding a meshoptimizer v1 index buffer.
struct IndexDecodeState {
    /// 16-entry opposite half-edge FIFO.
    edge_fifo: [(u32, u32); 16],
    /// Next write slot in `edge_fifo`.
    edge_fifo_offset: usize,
    /// 16-entry vertex index FIFO.
    vertex_fifo: [u32; 16],
    /// Next write slot in `vertex_fifo`.
    vertex_fifo_offset: usize,
    /// Next unseen sequential vertex index.
    next: u32,
    /// Last non-sequential vertex index for delta coding.
    last: u32,
}

impl IndexDecodeState {
    /// Creates an empty decoder state matching meshoptimizer's initial FIFOs.
    fn new() -> Self {
        Self {
            edge_fifo: [(u32::MAX, u32::MAX); 16],
            edge_fifo_offset: 0,
            vertex_fifo: [u32::MAX; 16],
            vertex_fifo_offset: 0,
            next: 0,
            last: 0,
        }
    }

    /// Decodes one triangle from its code byte, updating FIFOs and watermarks.
    fn decode_triangle(
        &mut self,
        code: u8,
        codeaux_table: &[u8],
        data: &mut &[u8],
    ) -> Result<[u32; 3], EncodeError> {
        if code < 0xf0 {
            let edge_age = usize::from(code >> 4);
            let (a, b) = self.edge_fifo[self.edge_fifo_offset.wrapping_sub(1 + edge_age) & 15];
            let fec = code & 15;
            let c = if fec == 0 {
                let v = self.next;
                self.next += 1;
                push_vertex_fifo(&mut self.vertex_fifo, &mut self.vertex_fifo_offset, v);
                v
            } else if fec < 13 {
                self.vertex_fifo[self.vertex_fifo_offset.wrapping_sub(1 + usize::from(fec)) & 15]
            } else if fec == 13 || fec == 14 {
                let v = if fec == 13 {
                    self.last.wrapping_add(1)
                } else {
                    self.last.wrapping_sub(1)
                };
                self.last = v;
                push_vertex_fifo(&mut self.vertex_fifo, &mut self.vertex_fifo_offset, v);
                v
            } else {
                let v = decode_index_delta(data, self.last)?;
                self.last = v;
                push_vertex_fifo(&mut self.vertex_fifo, &mut self.vertex_fifo_offset, v);
                v
            };
            push_edge_fifo(&mut self.edge_fifo, &mut self.edge_fifo_offset, c, b);
            push_edge_fifo(&mut self.edge_fifo, &mut self.edge_fifo_offset, a, c);
            return Ok([a, b, c]);
        }

        let (fea, codeaux) = if code < 0xfe {
            (0_u8, codeaux_table[usize::from(code & 15)])
        } else {
            let Some((&aux, rest)) = data.split_first() else {
                return Err(EncodeError::InvalidInput(
                    "truncated codeaux byte in meshopt index stream".to_owned(),
                ));
            };
            *data = rest;
            (if code == 0xfe { 0_u8 } else { 15_u8 }, aux)
        };
        let feb = codeaux >> 4;
        let fec = codeaux & 15;

        let a = if fea == 0 {
            let v = self.next;
            self.next += 1;
            v
        } else {
            let v = decode_index_delta(data, self.last)?;
            self.last = v;
            v
        };
        let b = decode_restart_corner(
            feb,
            &self.vertex_fifo,
            self.vertex_fifo_offset,
            &mut self.next,
            &mut self.last,
            data,
        )?;
        let c = decode_restart_corner(
            fec,
            &self.vertex_fifo,
            self.vertex_fifo_offset,
            &mut self.next,
            &mut self.last,
            data,
        )?;

        push_vertex_fifo(&mut self.vertex_fifo, &mut self.vertex_fifo_offset, a);
        if feb == 0 || feb == 15 {
            push_vertex_fifo(&mut self.vertex_fifo, &mut self.vertex_fifo_offset, b);
        }
        if fec == 0 || fec == 15 {
            push_vertex_fifo(&mut self.vertex_fifo, &mut self.vertex_fifo_offset, c);
        }
        push_edge_fifo(&mut self.edge_fifo, &mut self.edge_fifo_offset, b, a);
        push_edge_fifo(&mut self.edge_fifo, &mut self.edge_fifo_offset, c, b);
        push_edge_fifo(&mut self.edge_fifo, &mut self.edge_fifo_offset, a, c);
        Ok([a, b, c])
    }
}

/// Decodes a standard meshoptimizer v1 triangle index buffer (`0xe1`).
///
/// # Arguments
///
/// * `encoded` - Compressed meshoptimizer v1 index stream.
/// * `index_count` - Expected number of indices (must be a multiple of 3).
///
/// # Returns
///
/// The decoded triangle vertex indices (`index_count` elements).
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `index_count` is not a multiple of 3, the header is not `0xe1`, or the
/// stream is truncated or has trailing bytes.
pub fn decode_index_buffer(encoded: &[u8], index_count: usize) -> Result<Vec<u32>, EncodeError> {
    if !index_count.is_multiple_of(3) {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt index count must be a multiple of 3, got {index_count}"
        )));
    }
    let tri_count = index_count / 3;
    let min_len = 1 + tri_count + CODEAUX_TABLE_LEN;
    if encoded.len() < min_len {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt index stream is too short: {} bytes (need at least {min_len})",
            encoded.len()
        )));
    }
    if encoded[0] != INDEX_HEADER_V1 {
        return Err(EncodeError::InvalidInput(format!(
            "unsupported meshopt index header 0x{:02x}, expected 0x{:02x}",
            encoded[0], INDEX_HEADER_V1
        )));
    }

    let codes = &encoded[1..=tri_count];
    let table_start = encoded.len() - CODEAUX_TABLE_LEN;
    let mut data = &encoded[1 + tri_count..table_start];
    let codeaux_table = &encoded[table_start..];

    let mut out = Vec::with_capacity(index_count);
    let mut state = IndexDecodeState::new();
    for &code in codes {
        let tri = state.decode_triangle(code, codeaux_table, &mut data)?;
        out.extend_from_slice(&tri);
    }

    if !data.is_empty() {
        return Err(EncodeError::InvalidInput(format!(
            "meshopt index stream has {} trailing bytes",
            data.len()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_buffer_empty_roundtrip_and_golden_bytes() {
        let encoded = encode_vertex_buffer(&[], 0, 28).expect("empty encode");
        assert_eq!(encoded.len(), 29);
        assert_eq!(encoded[0], VERTEX_HEADER_V0);
        assert!(encoded[1..].iter().all(|&b| b == 0));

        let decoded = decode_vertex_buffer(&encoded, 0, 28).expect("empty decode");
        assert!(decoded.is_empty());
    }

    #[test]
    fn vertex_buffer_single_triangle_roundtrip_and_deterministic() {
        let mut raw = Vec::with_capacity(3 * 28);
        for v in 0_u16..3 {
            let vf = f32::from(v);
            let x = 0.25 + vf * 0.01;
            let y = 0.50 + vf * 0.02;
            let z = 10.0 + vf * 1.5;
            raw.extend_from_slice(&x.to_le_bytes());
            raw.extend_from_slice(&y.to_le_bytes());
            raw.extend_from_slice(&z.to_le_bytes());
            raw.extend_from_slice(&(vf * 0.5).to_le_bytes());
            raw.extend_from_slice(&(1.0 - vf * 0.25).to_le_bytes());
            raw.extend_from_slice(&[0, 0, 127, 0]);
            raw.extend_from_slice(&[200, 180, 160, 0]);
        }

        let enc_a = encode_vertex_buffer(&raw, 3, 28).expect("encode a");
        let enc_b = encode_vertex_buffer(&raw, 3, 28).expect("encode b");
        assert_eq!(enc_a, enc_b);
        assert_eq!(enc_a[0], VERTEX_HEADER_V0);

        let decoded = decode_vertex_buffer(&enc_a, 3, 28).expect("decode");
        assert_eq!(decoded, raw);
    }

    #[test]
    fn vertex_buffer_multi_block_all_bit_widths_roundtrip() {
        let vertex_count = 300_usize;
        let mut raw = vec![0_u8; vertex_count * 28];
        for i in 0..vertex_count {
            let base = i * 28;
            let idx_u16 = u16::try_from(i).expect("vertex index fits u16");
            // Channel 0: constant (0-bit groups)
            raw[base] = 42;
            // Channel 1: +1 steps (2-bit groups, zigzag(1) = 2 < 4)
            raw[base + 1] = u8::try_from(i & 0xff).expect("masked u8");
            // Channel 2: +3 steps (4-bit groups, zigzag(3) = 6 < 16)
            raw[base + 2] = u8::try_from((i * 3) & 0xff).expect("masked u8");
            // Channel 3: large steps (8-bit groups)
            raw[base + 3] = u8::try_from((i * 97) & 0xff).expect("masked u8");
            // Remaining channels: mixed floats
            let f = f32::from(idx_u16) * 0.125;
            raw[base + 4..base + 8].copy_from_slice(&f.to_le_bytes());
        }

        let encoded = encode_vertex_buffer(&raw, vertex_count, 28).expect("encode multi-block");
        let decoded = decode_vertex_buffer(&encoded, vertex_count, 28).expect("decode multi-block");
        assert_eq!(decoded, raw);
    }

    #[test]
    fn index_buffer_empty_and_single_triangle_golden() {
        let empty = encode_index_buffer(&[]).expect("empty index encode");
        assert_eq!(empty.len(), 1 + CODEAUX_TABLE_LEN);
        assert_eq!(empty[0], INDEX_HEADER_V1);
        assert_eq!(
            decode_index_buffer(&empty, 0).expect("empty decode"),
            Vec::<u32>::new()
        );

        let one_tri = encode_index_buffer(&[0, 1, 2]).expect("1-tri encode");
        assert_eq!(one_tri[0], INDEX_HEADER_V1);
        assert_eq!(one_tri[1], 0xf0);
        assert_eq!(one_tri.len(), 2 + CODEAUX_TABLE_LEN);
        assert_eq!(
            decode_index_buffer(&one_tri, 3).expect("1-tri decode"),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn index_buffer_shared_edges_fifo_and_jumps_roundtrip() {
        // Quad (shared edge), fan (vertex FIFO), and large non-sequential jump (varint delta).
        let indices = vec![
            0, 1, 2, 2, 1, 3, 3, 1, 4, 100, 101, 102, 102, 101, 103, 0, 103, 5000, 5000, 103, 12,
        ];
        let enc_a = encode_index_buffer(&indices).expect("encode complex");
        let enc_b = encode_index_buffer(&indices).expect("encode complex repeat");
        assert_eq!(enc_a, enc_b);
        let decoded = decode_index_buffer(&enc_a, indices.len()).expect("decode complex");
        assert_eq!(decoded, indices);
    }

    #[test]
    fn codecs_reject_bad_headers_and_invalid_lengths() {
        let mut bad_v = encode_vertex_buffer(&[], 0, 28).expect("ok");
        bad_v[0] = 0xa1;
        assert!(decode_vertex_buffer(&bad_v, 0, 28).is_err());
        assert!(encode_vertex_buffer(&[0; 10], 1, 10).is_err());

        let mut bad_i = encode_index_buffer(&[0, 1, 2]).expect("ok");
        bad_i[0] = 0xe0;
        assert!(decode_index_buffer(&bad_i, 3).is_err());
        assert!(encode_index_buffer(&[0, 1]).is_err());
    }
}
