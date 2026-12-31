//! The lobby's thumbnail of a running match (M41, D61): the minimap's
//! terrain, territory and dots drawn on the CPU, because the server has no
//! GPU, from a snapshot the hub released after the viewers' delay.

use std::ops::RangeInclusive;

use specula_assets::shore::TILE_SIZE;
use specula_assets::wire::HEIGHT_UNITS_PER_METRE;

use crate::feed::Terrain;
use crate::terrain;
use crate::view::Thumb;

/// The same colours as the client's minimap terrain picture.
const SHALLOW_WATER: [f32; 3] = [112.0, 152.0, 192.0];
const DEEP_WATER: [f32; 3] = [80.0, 120.0, 160.0];
const OWNER_MASK: u8 = 0x1F;
const TERRITORY_FILL: f32 = 0.30;
const TERRITORY_BORDER: f32 = 0.60;
const MISSING_TILE: u16 = 0xFFFF;
/// Toward the north-west and above, so ridges read as raised.
const LIGHT: [f32; 3] = [-0.5, 0.7, 0.5];
/// Shade curve: base and gain applied to the terrain's dot-product light.
const SHADE_BASE: f32 = 0.75;
const SHADE_GAIN: f32 = 0.5;
const SHADE_RANGE: RangeInclusive<f32> = 0.6..=1.25;
/// Half extents of a unit and structure dot around its centre, in pixels.
const UNIT_DOT: (i32, i32) = (0, 1);
const STRUCTURE_DOT: (i32, i32) = (1, 1);

/// WebP bytes, or None when the terrain is empty or the encoder fails.
pub fn render(thumb: &Thumb, terrain: &Terrain) -> Option<Vec<u8>> {
    let tiles = terrain.tiles_per_side as usize;
    if tiles == 0 || terrain.tiles.len() < tiles * tiles {
        return None;
    }
    let vertices = tiles + 1;
    if terrain.heights.len() < vertices * vertices {
        return None;
    }
    let thumbs = &crate::config::tuning().thumbnails;
    let size = thumbs.size;
    let palette: Vec<u32> = terrain
        .textures
        .iter()
        .map(|name| terrain::color(name).0)
        .collect();
    let height = |i: usize, j: usize| {
        f32::from(terrain.heights[j.min(tiles) * vertices + i.min(tiles)]) / HEIGHT_UNITS_PER_METRE
    };
    let water = terrain.water_level as f32 / crate::wire::FIXED_ONE as f32;
    let length = (LIGHT[0] * LIGHT[0] + LIGHT[1] * LIGHT[1] + LIGHT[2] * LIGHT[2]).sqrt();

    let mut rgb = vec![0u8; size * size * 3];
    for py in 0..size {
        // The map's +z is up on the minimap.
        let v = 1.0 - (py as f32 + 0.5) / size as f32;
        let j = ((v * tiles as f32) as usize).min(tiles - 1);
        for px in 0..size {
            let u = (px as f32 + 0.5) / size as f32;
            let i = ((u * tiles as f32) as usize).min(tiles - 1);
            let average =
                (height(i, j) + height(i + 1, j) + height(i, j + 1) + height(i + 1, j + 1)) / 4.0;
            let unknown = thumb
                .known
                .as_ref()
                .is_some_and(|known| !known.get(j * tiles + i).copied().unwrap_or(false));
            let mut color = if unknown {
                [0.0; 3]
            } else if average < water {
                if average > water - terrain.shallow_depth {
                    SHALLOW_WATER
                } else {
                    DEEP_WATER
                }
            } else {
                let index = terrain.tiles[j * tiles + i];
                let base = if index == MISSING_TILE {
                    terrain::UNKNOWN_COLOR
                } else {
                    palette
                        .get(usize::from(index))
                        .copied()
                        .unwrap_or(terrain::UNKNOWN_COLOR)
                };
                let slope_x =
                    (height(i + 1, j) - height(i.saturating_sub(1), j)) / (2.0 * TILE_SIZE);
                let slope_z =
                    (height(i, j + 1) - height(i, j.saturating_sub(1))) / (2.0 * TILE_SIZE);
                let normal_length = (slope_x * slope_x + 1.0 + slope_z * slope_z).sqrt();
                let lit =
                    (-slope_x * LIGHT[0] + LIGHT[1] - slope_z * LIGHT[2]) / normal_length / length;
                let shade =
                    (SHADE_BASE + SHADE_GAIN * lit).clamp(*SHADE_RANGE.start(), *SHADE_RANGE.end());
                [
                    ((base >> 16) & 0xFF) as f32 * shade,
                    ((base >> 8) & 0xFF) as f32 * shade,
                    (base & 0xFF) as f32 * shade,
                ]
            };
            if !unknown
                && let Some(territory) = &thumb.territory
                && territory.width > 0
                && territory.height > 0
            {
                let (w, h) = (territory.width as usize, territory.height as usize);
                let cx = ((u * w as f32) as usize).min(w - 1);
                let cy = ((v * h as f32) as usize).min(h - 1);
                let owner_at = |x: usize, y: usize| territory.tiles[y * w + x] & OWNER_MASK;
                let owner = owner_at(cx, cy);
                if owner != 0 {
                    let edge = cx == 0
                        || cy == 0
                        || cx + 1 == w
                        || cy + 1 == h
                        || owner_at(cx - 1, cy) != owner
                        || owner_at(cx + 1, cy) != owner
                        || owner_at(cx, cy - 1) != owner
                        || owner_at(cx, cy + 1) != owner;
                    let weight = if edge {
                        TERRITORY_BORDER
                    } else {
                        TERRITORY_FILL
                    };
                    let tint = thumb.colors.get(usize::from(owner)).copied().unwrap_or(0);
                    mix(&mut color, tint, weight);
                }
            }
            let at = (py * size + px) * 3;
            for (channel, value) in color.iter().enumerate() {
                rgb[at + channel] = value.clamp(0.0, 255.0) as u8;
            }
        }
    }

    if thumb.map_size > 0 {
        for dot in &thumb.dots {
            // Positions are in 1/16 m.
            let u =
                dot.x as f32 / crate::wire::POSITION_UNITS_PER_METRE as f32 / thumb.map_size as f32;
            let v =
                dot.z as f32 / crate::wire::POSITION_UNITS_PER_METRE as f32 / thumb.map_size as f32;
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                continue;
            }
            let cx = (u * size as f32) as i32;
            let cy = ((1.0 - v) * size as f32) as i32;
            // A unit is 2x2 pixels and a structure 3x3, so both show at 256.
            let (before, after) = if dot.structure {
                STRUCTURE_DOT
            } else {
                UNIT_DOT
            };
            for y in (cy - before).max(0)..=(cy + after).min(size as i32 - 1) {
                for x in (cx - before).max(0)..=(cx + after).min(size as i32 - 1) {
                    let at = (y as usize * size + x as usize) * 3;
                    rgb[at] = (dot.color >> 16) as u8;
                    rgb[at + 1] = (dot.color >> 8) as u8;
                    rgb[at + 2] = dot.color as u8;
                }
            }
        }
    }

    let encoded = webp::Encoder::from_rgb(&rgb, size as u32, size as u32)
        .encode_simple(false, thumbs.quality)
        .ok()?;
    Some(encoded.to_vec())
}

fn mix(color: &mut [f32; 3], tint: u32, weight: f32) {
    let tint = [
        ((tint >> 16) & 0xFF) as f32,
        ((tint >> 8) & 0xFF) as f32,
        (tint & 0xFF) as f32,
    ];
    for (value, tint) in color.iter_mut().zip(tint) {
        *value += (tint - *value) * weight;
    }
}
