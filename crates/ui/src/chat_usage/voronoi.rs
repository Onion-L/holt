//! Weighted Power-Voronoi (Laguerre-Voronoi) geometry for the Kanso Context
//! Garden: capacity-constrained convex cells with uniform dark mortar gaps,
//! squircle-rounded corners, and equidistant inward sand ripples for `Free`.

use gpui::{PathBuilder, Pixels, Point, point, px};

/// Input descriptor for a single Voronoi stone or the `Free` sand region.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct VoronoiInput {
    pub(super) id: String,
    pub(super) visual_weight: f32,
    pub(super) is_free: bool,
}

/// Computed convex stone geometry in local `[0, width] x [0, height]` pixels.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct VoronoiCell {
    pub(super) id: String,
    pub(super) is_free: bool,
    pub(super) polygon: Vec<(f32, f32)>,
    pub(super) ripples: Vec<Vec<(f32, f32)>>,
    pub(super) centroid: (f32, f32),
    /// Center of the largest inscribed circle (Chebyshev center) of `polygon`.
    pub(super) visual_center: (f32, f32),
    pub(super) inradius: f32,
    /// Horizontal text width guaranteed to stay inside the stone near
    /// `visual_center`, inset for the rim/chamfer clearance.
    pub(super) safe_text_chord: f32,
}

const OUTER_PAD: f32 = 8.0;
const STONE_GAP: f32 = 5.5;
const RIPPLE_FIRST_STEP: f32 = 6.5;
const RIPPLE_STEP: f32 = 6.8;
const RIPPLE_MAX_OFFSET: f32 = 90.0;
const RIPPLE_MIN_AREA: f32 = 160.0;
const RIPPLE_MAX_COUNT: usize = 5;
/// Label clear-zone half-extents `(half_width, half_height)` around
/// `visual_center` for `Free` stones at each label tier rendered by
/// `chat_usage.rs`, keeping sand ripples out of the text frame.
const RIPPLE_CLEAR_FULL: (f32, f32) = (28.0, 22.0);
const RIPPLE_CLEAR_COMPACT: (f32, f32) = (22.0, 18.0);
const RIPPLE_CLEAR_TOKENS: (f32, f32) = (19.0, 10.0);
const FULL_LABEL_MIN_INRADIUS: f32 = 36.0;
const COMPACT_LABEL_MIN_INRADIUS: f32 = 22.0;
const TOKENS_LABEL_MIN_INRADIUS: f32 = 12.0;
/// Accept the area centroid as `visual_center` when it preserves at least this
/// fraction of the Chebyshev inradius, preventing slightly tapered strips and
/// pills from pinning labels against one cap.
const VISUAL_CENTER_CENTROID_RATIO: f32 = 0.92;
/// Inset from the inscribed circle radius reserved for the stone rim stroke
/// (at most 1.6px, half inside the path) plus anti-alias/fillet clearance.
const TEXT_SAFE_INSET: f32 = 4.0;

#[derive(Clone)]
struct Site {
    id: String,
    is_free: bool,
    target_area: f32,
    x: f32,
    y: f32,
    power: f32,
}

/// Computes capacity-constrained weighted Voronoi cells within `(width, height)`.
///
/// Active stones anchor left-to-center by descending weight while `Free` rests
/// in the upper-right sand pocket; small pebbles settle in the lower-right.
pub(super) fn compute_weighted_voronoi(
    items: &[VoronoiInput],
    width: f32,
    height: f32,
) -> Vec<VoronoiCell> {
    if items.is_empty() || width < OUTER_PAD * 4.0 || height < OUTER_PAD * 4.0 {
        return Vec::new();
    }

    let inner_w = (width - OUTER_PAD * 2.0).max(40.0);
    let inner_h = (height - OUTER_PAD * 2.0).max(40.0);
    let total_area = inner_w * inner_h;
    let raw_total: f32 = items
        .iter()
        .map(|item| item.visual_weight.max(0.0001))
        .sum::<f32>()
        .max(0.0001);
    let floor_weight = if items.len() > 1 {
        raw_total * 0.020
    } else {
        0.0
    };
    let effective_weight = |item: &VoronoiInput| floor_weight + item.visual_weight.max(0.0001);
    let total_weight: f32 = items.iter().map(effective_weight).sum::<f32>().max(0.0001);

    let mut active: Vec<&VoronoiInput> = items.iter().filter(|item| !item.is_free).collect();
    active.sort_by(|a, b| {
        b.visual_weight
            .partial_cmp(&a.visual_weight)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    let free_items: Vec<&VoronoiInput> = items.iter().filter(|item| item.is_free).collect();
    let has_free = !free_items.is_empty();
    let active_count = active.len();

    let mut sites: Vec<Site> = active
        .iter()
        .enumerate()
        .map(|(rank, item)| {
            let target_area = total_area * (effective_weight(item) / total_weight);
            let (rx, ry) = seed_fraction(rank, active_count, has_free);
            Site {
                id: item.id.clone(),
                is_free: false,
                target_area,
                x: OUTER_PAD + inner_w * rx,
                y: OUTER_PAD + inner_h * ry,
                power: (target_area / std::f32::consts::PI) * 0.55,
            }
        })
        .chain(free_items.iter().map(|item| {
            let target_area = total_area * (effective_weight(item) / total_weight);
            Site {
                id: item.id.clone(),
                is_free: true,
                target_area,
                x: OUTER_PAD + inner_w * 0.88,
                y: OUTER_PAD + inner_h * 0.18,
                power: (target_area / std::f32::consts::PI) * 0.55,
            }
        }))
        .collect();

    let bounding_box = vec![
        (OUTER_PAD, OUTER_PAD),
        (width - OUTER_PAD, OUTER_PAD),
        (width - OUTER_PAD, height - OUTER_PAD),
        (OUTER_PAD, height - OUTER_PAD),
    ];

    relax_sites(&mut sites, &bounding_box, total_area, width, height);

    sites
        .iter()
        .enumerate()
        .map(|(idx, site)| {
            let poly = clean_polygon(&clip_site(&sites, idx, &bounding_box, STONE_GAP * 0.5), 1.6);
            let (_, _, centroid) = polygon_stats(&poly);
            let (visual_center, inradius) = if poly.len() >= 3 {
                select_visual_center(&poly, centroid)
            } else {
                (centroid, 0.0)
            };
            let safe_text_chord = safe_text_chord(inradius);
            let ripples = if site.is_free && poly.len() >= 3 {
                build_sand_ripples(&poly, visual_center, inradius)
            } else {
                Vec::new()
            };
            VoronoiCell {
                id: site.id.clone(),
                is_free: site.is_free,
                polygon: poly,
                ripples,
                centroid,
                visual_center,
                inradius,
                safe_text_chord,
            }
        })
        .collect()
}

fn seed_fraction(rank: usize, active_count: usize, has_free: bool) -> (f32, f32) {
    if has_free && active_count == 1 {
        return (0.38, 0.58);
    }
    if has_free && active_count == 2 {
        return match rank {
            0 => (0.25, 0.52),
            _ => (0.62, 0.68),
        };
    }
    if has_free {
        return match rank {
            0 => (0.20, 0.34),
            1 => (0.52, 0.30),
            2 => (0.24, 0.78),
            3 => (0.76, 0.64),
            4 => (0.54, 0.78),
            5 => (0.84, 0.84),
            other => {
                let sub = other - 6;
                (0.84 - ((sub % 3) as f32) * 0.12, 0.84)
            }
        };
    }
    match rank {
        0 => (0.24, 0.50),
        1 => (0.58, 0.28),
        2 => (0.55, 0.75),
        3 => (0.85, 0.57),
        4 => (0.72, 0.77),
        other => {
            let sub = other - 5;
            (0.86 - ((sub % 2) as f32) * 0.10, 0.80)
        }
    }
}

fn relax_sites(
    sites: &mut [Site],
    bounding_box: &[(f32, f32)],
    total_area: f32,
    width: f32,
    height: f32,
) {
    if sites.len() <= 1 {
        return;
    }
    let min_x = (OUTER_PAD + 20.0).min(width * 0.45);
    let max_x = (width - OUTER_PAD - 20.0).max(width * 0.55);
    let min_y = (OUTER_PAD + 20.0).min(height * 0.45);
    let max_y = (height - OUTER_PAD - 20.0).max(height * 0.55);

    let mut best_all_present: Option<(f32, Vec<Site>)> = None;

    for iter in 0..120 {
        // First half solves full tessellation with Lloyd centroid smoothing;
        // second half includes the painted mortar half-gap so smaller stones
        // retain area and inradius.
        let half_gap = if iter >= 55 { STONE_GAP * 0.5 } else { 0.0 };
        let polys: Vec<Vec<(f32, f32)>> = (0..sites.len())
            .map(|idx| clip_site(sites, idx, bounding_box, half_gap))
            .collect();
        let stats: Vec<(f32, (f32, f32))> = polys
            .iter()
            .map(|poly| {
                let (_, area, centroid) = polygon_stats(poly);
                (area, centroid)
            })
            .collect();

        let active_sum: f32 = stats.iter().map(|s| s.0).sum::<f32>().max(1.0);
        if half_gap > 0.0 && stats.iter().all(|(area, _)| *area > 20.0) {
            let max_rel_err = stats
                .iter()
                .enumerate()
                .map(|(i, (area, _))| {
                    let target = active_sum * (sites[i].target_area / total_area);
                    (*area - target).abs() / target.max(1.0)
                })
                .fold(0.0_f32, f32::max);
            if best_all_present
                .as_ref()
                .is_none_or(|(best_err, _)| max_rel_err < *best_err)
            {
                best_all_present = Some((max_rel_err, sites.to_vec()));
            }
        }

        let (donor_idx, _) = stats
            .iter()
            .enumerate()
            .max_by(|(ia, (aa, _)), (ib, (ab, _))| {
                let ra = aa / sites[*ia].target_area.max(1.0);
                let rb = ab / sites[*ib].target_area.max(1.0);
                ra.partial_cmp(&rb).unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or((0, &(0.0, (width * 0.5, height * 0.5))));
        let donor_target = polys
            .get(donor_idx)
            .and_then(|poly| {
                let ds = (sites[donor_idx].x, sites[donor_idx].y);
                poly.iter().copied().max_by(|a, b| {
                    let da = (a.0 - ds.0).hypot(a.1 - ds.1);
                    let db = (b.0 - ds.0).hypot(b.1 - ds.1);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
            })
            .unwrap_or((width * 0.5, height * 0.5));

        let step_gain = if iter < 55 {
            0.48
        } else if iter < 90 {
            0.34
        } else {
            0.22
        };
        let move_lerp: f32 = if iter < 55 {
            0.24
        } else if iter < 90 {
            0.08
        } else {
            0.02
        };

        let snapshot = sites.to_vec();
        let inner_w = (width - OUTER_PAD * 2.0).max(40.0);
        let inner_h = (height - OUTER_PAD * 2.0).max(40.0);
        for (i, site) in sites.iter_mut().enumerate() {
            let (area, centroid) = stats[i];
            let target = active_sum * (site.target_area / total_area);
            let free_anchor = site.is_free.then(|| {
                let side = site.target_area.sqrt();
                let ax =
                    (width - OUTER_PAD - (side * 0.48).min(inner_w * 0.35)).clamp(min_x, max_x);
                let ay = (OUTER_PAD + (side * 0.48).min(inner_h * 0.35)).clamp(min_y, max_y);
                (ax, ay)
            });
            if area < 16.0 {
                // Guarantee the vanished/sliver site re-emerges around its
                // anchor (upper-right pocket for `Free`, donor edge otherwise)
                // by raising its power just above the local Laguerre envelope.
                let target_pt = free_anchor.unwrap_or(donor_target);
                let nx = site.x + (target_pt.0 - site.x) * 0.35;
                let ny = site.y + (target_pt.1 - site.y) * 0.35;
                site.x = nx.clamp(min_x, max_x);
                site.y = ny.clamp(min_y, max_y);
                let envelope = snapshot
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i)
                    .map(|(_, sj)| {
                        let dx = sj.x - site.x;
                        let dy = sj.y - site.y;
                        sj.power - (dx * dx + dy * dy)
                    })
                    .fold(f32::NEG_INFINITY, f32::max);
                if envelope.is_finite() {
                    site.power = envelope + (target / std::f32::consts::PI).max(250.0);
                } else {
                    site.power += 400.0;
                }
            } else {
                if let Some((ax, ay)) = free_anchor {
                    let desired_x = centroid.0.max(ax);
                    let desired_y = centroid.1.min(ay);
                    let anchor_lerp = move_lerp.max(0.18);
                    site.x = (site.x + (desired_x - site.x) * anchor_lerp).clamp(min_x, max_x);
                    site.y = (site.y + (desired_y - site.y) * anchor_lerp).clamp(min_y, max_y);
                } else {
                    site.x = (site.x + (centroid.0 - site.x) * move_lerp).clamp(min_x, max_x);
                    site.y = (site.y + (centroid.1 - site.y) * move_lerp).clamp(min_y, max_y);
                }
                let err_area = target - area;
                let max_step = (target.max(1200.0) * 0.55).min(total_area * 0.035);
                site.power += (err_area * step_gain).clamp(-max_step, max_step);
            }
        }

        separate_colliding_sites(sites);

        let mean_power = sites.iter().map(|s| s.power).sum::<f32>() / sites.len() as f32;
        for site in sites.iter_mut() {
            site.power -= mean_power;
        }
    }

    let final_ok = (0..sites.len()).all(|idx| {
        let poly = clip_site(sites, idx, bounding_box, STONE_GAP * 0.5);
        poly.len() >= 3 && polygon_stats(&poly).1 > 20.0
    });
    if !final_ok && let Some((_, recovered)) = best_all_present {
        sites.clone_from_slice(&recovered);
    }
}

fn separate_colliding_sites(sites: &mut [Site]) {
    for i in 0..sites.len() {
        for j in (i + 1)..sites.len() {
            let dx = sites[j].x - sites[i].x;
            let dy = sites[j].y - sites[i].y;
            let dist = dx.hypot(dy);
            if dist < 10.0 {
                let (nx, ny) = if dist > 0.01 {
                    (dx / dist, dy / dist)
                } else {
                    (1.0, 0.0)
                };
                sites[i].x -= nx * 4.0;
                sites[i].y -= ny * 4.0;
                sites[j].x += nx * 4.0;
                sites[j].y += ny * 4.0;
            }
        }
    }
}

fn clip_site(
    sites: &[Site],
    idx: usize,
    bounding_box: &[(f32, f32)],
    half_gap: f32,
) -> Vec<(f32, f32)> {
    let si = &sites[idx];
    let mut poly = bounding_box.to_vec();
    for (j, sj) in sites.iter().enumerate() {
        if j == idx {
            continue;
        }
        let a = 2.0 * (sj.x - si.x);
        let b = 2.0 * (sj.y - si.y);
        let len = a.hypot(b);
        if len < 1e-4 {
            continue;
        }
        let c = (sj.x * sj.x + sj.y * sj.y - sj.power) - (si.x * si.x + si.y * si.y - si.power);
        poly = clip_poly_half_plane(&poly, a / len, b / len, c / len - half_gap);
        if poly.len() < 3 {
            return Vec::new();
        }
    }
    poly
}

/// Clips a convex polygon to the half-plane `nx * x + ny * y <= limit`.
///
/// Output keeps the input winding. Consecutive near-identical points (for
/// example a vertex lying on the clip line) are dropped so downstream insets
/// and strokes never see zero-length edges.
fn clip_poly_half_plane(poly: &[(f32, f32)], nx: f32, ny: f32, limit: f32) -> Vec<(f32, f32)> {
    if poly.len() < 3 || !nx.is_finite() || !ny.is_finite() || !limit.is_finite() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(poly.len() + 2);
    let eps = 1e-5;
    let push_unique = |out: &mut Vec<(f32, f32)>, p: (f32, f32)| {
        if !p.0.is_finite() || !p.1.is_finite() {
            return;
        }
        if let Some(last) = out.last()
            && (p.0 - last.0).hypot(p.1 - last.1) <= 1e-4
        {
            return;
        }
        out.push(p);
    };
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        let da = nx * a.0 + ny * a.1 - limit;
        let db = nx * b.0 + ny * b.1 - limit;
        let in_a = da <= eps;
        let in_b = db <= eps;
        match (in_a, in_b) {
            (true, true) => push_unique(&mut out, b),
            (true, false) => {
                let denom = da - db;
                if denom.abs() > 1e-9 {
                    let t = (da / denom).clamp(0.0, 1.0);
                    push_unique(&mut out, (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)));
                }
            }
            (false, true) => {
                let denom = da - db;
                if denom.abs() > 1e-9 {
                    let t = (da / denom).clamp(0.0, 1.0);
                    push_unique(&mut out, (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)));
                }
                push_unique(&mut out, b);
            }
            (false, false) => {}
        }
    }
    if out.len() >= 2 {
        let first = out[0];
        let last = out[out.len() - 1];
        if (first.0 - last.0).hypot(first.1 - last.1) <= 1e-4 {
            out.pop();
        }
    }
    if out.len() < 3 { Vec::new() } else { out }
}

fn polygon_stats(poly: &[(f32, f32)]) -> (f32, f32, (f32, f32)) {
    if poly.len() < 3 {
        return (0.0, 0.0, poly.first().copied().unwrap_or((0.0, 0.0)));
    }
    let mut sa2 = 0.0;
    let mut cx = 0.0;
    let mut cy = 0.0;
    for i in 0..poly.len() {
        let p0 = poly[i];
        let p1 = poly[(i + 1) % poly.len()];
        let cross = p0.0 * p1.1 - p1.0 * p0.1;
        sa2 += cross;
        cx += (p0.0 + p1.0) * cross;
        cy += (p0.1 + p1.1) * cross;
    }
    let signed_area = sa2 * 0.5;
    if signed_area.abs() < 1e-4 {
        return (signed_area, 0.0, poly[0]);
    }
    (
        signed_area,
        signed_area.abs(),
        (cx / (3.0 * sa2), cy / (3.0 * sa2)),
    )
}

fn clean_polygon(poly: &[(f32, f32)], min_edge: f32) -> Vec<(f32, f32)> {
    if poly.len() < 3 {
        return Vec::new();
    }
    let mut res: Vec<(f32, f32)> = Vec::with_capacity(poly.len());
    for &cur in poly {
        let prev = res.last().copied().unwrap_or(poly[poly.len() - 1]);
        if (cur.0 - prev.0).hypot(cur.1 - prev.1) >= min_edge {
            res.push(cur);
        }
    }
    if res.len() >= 3 {
        let first = res[0];
        let last = res[res.len() - 1];
        if (first.0 - last.0).hypot(first.1 - last.1) < min_edge {
            res.pop();
        }
    }
    res
}

/// Removes consecutive duplicate vertices without dropping small-but-real
/// corners, so drawn paths keep the same vertex set as hit-testing/ripples.
fn dedupe_ring(poly: &[(f32, f32)], eps: f32) -> Vec<(f32, f32)> {
    let mut out: Vec<(f32, f32)> = Vec::with_capacity(poly.len());
    for &p in poly {
        if !p.0.is_finite() || !p.1.is_finite() {
            continue;
        }
        if out
            .last()
            .is_none_or(|last| (p.0 - last.0).hypot(p.1 - last.1) > eps)
        {
            out.push(p);
        }
    }
    while out.len() >= 2 {
        let first = out[0];
        let last = out[out.len() - 1];
        if (first.0 - last.0).hypot(first.1 - last.1) <= eps {
            out.pop();
        } else {
            break;
        }
    }
    out
}

/// Drops only collinear micro-vertices (perpendicular deviation <= `tolerance`),
/// never short edges or real corners.
fn remove_collinear_points(poly: Vec<(f32, f32)>, tolerance: f32) -> Vec<(f32, f32)> {
    let mut pts = poly;
    loop {
        if pts.len() < 3 {
            return Vec::new();
        }
        let n = pts.len();
        let mut out = Vec::with_capacity(n);
        let mut removed = false;
        for i in 0..n {
            let prev = pts[(i + n - 1) % n];
            let cur = pts[i];
            let next = pts[(i + 1) % n];
            let ax = cur.0 - prev.0;
            let ay = cur.1 - prev.1;
            let bx = next.0 - cur.0;
            let by = next.1 - cur.1;
            let base_x = next.0 - prev.0;
            let base_y = next.1 - prev.1;
            let base_len = base_x.hypot(base_y);
            let dist = if base_len > 1e-6 {
                (ax * base_y - ay * base_x).abs() / base_len
            } else {
                0.0
            };
            let forward = ax * bx + ay * by > 0.0;
            if dist <= tolerance && forward {
                removed = true;
                continue;
            }
            out.push(cur);
        }
        if !removed {
            return out;
        }
        pts = out;
    }
}

/// Uniform-offset inward inset of a convex polygon via half-plane clipping.
///
/// Screen coordinates use +x right and +y down. A polygon with positive signed
/// area (shoelace) is visually clockwise; its outward edge normal is
/// `(dy, -dx) / len`. Negative winding is reversed first, then every original
/// edge half-plane is shifted inward by `offset` and clipped with
/// `clip_poly_half_plane`. The intersection of those half-planes is the exact
/// concentric inset (convex, same winding as the normalized input); it is
/// empty as soon as the inset degenerates.
fn inset_convex_polygon(poly: &[(f32, f32)], offset: f32) -> Vec<(f32, f32)> {
    if poly.len() < 3 || !offset.is_finite() || offset < 0.0 {
        return Vec::new();
    }
    let (signed_area, area, _) = polygon_stats(poly);
    if signed_area.abs() < 1e-6 || area < 1e-4 {
        return Vec::new();
    }
    let normalized: Vec<(f32, f32)> = if signed_area < 0.0 {
        poly.iter().rev().copied().collect()
    } else {
        poly.to_vec()
    };
    let normalized = dedupe_ring(&normalized, 1e-4);
    if normalized.len() < 3 {
        return Vec::new();
    }
    let mut out = normalized.clone();
    for i in 0..normalized.len() {
        let a = normalized[i];
        let b = normalized[(i + 1) % normalized.len()];
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let len = dx.hypot(dy);
        if len < 1e-5 {
            continue;
        }
        // Positive signed_area in screen coordinates has outward normal (dy, -dx).
        let nx = dy / len;
        let ny = -dx / len;
        let limit = nx * a.0 + ny * a.1 - offset;
        out = clip_poly_half_plane(&out, nx, ny, limit);
        if out.len() < 3 {
            return Vec::new();
        }
    }
    let out = remove_collinear_points(out, 1e-4);
    if out.len() < 3 {
        return Vec::new();
    }
    let (inset_signed_area, inset_area, _) = polygon_stats(&out);
    if !inset_area.is_finite() || inset_area < 1e-4 || inset_signed_area <= 0.0 {
        return Vec::new();
    }
    out
}

fn ripple_clear_half_extents(inradius: f32) -> Option<(f32, f32)> {
    if !inradius.is_finite() {
        return None;
    }
    if inradius >= FULL_LABEL_MIN_INRADIUS {
        Some(RIPPLE_CLEAR_FULL)
    } else if inradius >= COMPACT_LABEL_MIN_INRADIUS {
        Some(RIPPLE_CLEAR_COMPACT)
    } else if inradius >= TOKENS_LABEL_MIN_INRADIUS {
        Some(RIPPLE_CLEAR_TOKENS)
    } else {
        None
    }
}

fn clear_box_fits_inside(
    poly: &[(f32, f32)],
    center: (f32, f32),
    half_width: f32,
    half_height: f32,
) -> bool {
    let corners = [
        (center.0 - half_width, center.1 - half_height),
        (center.0 + half_width, center.1 - half_height),
        (center.0 + half_width, center.1 + half_height),
        (center.0 - half_width, center.1 + half_height),
    ];
    corners.into_iter().all(|pt| point_in_polygon(pt, poly))
}

/// Builds concentric sand ripples as cumulative uniform-offset half-plane
/// insets of the `Free` cell boundary, outer to inner. Stops at
/// `RIPPLE_MAX_COUNT`, once the inset is empty or under `RIPPLE_MIN_AREA`,
/// would not strictly shrink inside the previous ripple, or would enter the
/// calm label clear-zone around `visual_center`.
fn build_sand_ripples(
    poly: &[(f32, f32)],
    visual_center: (f32, f32),
    inradius: f32,
) -> Vec<Vec<(f32, f32)>> {
    let mut ripples = Vec::new();
    let (_, free_area, _) = polygon_stats(poly);
    if poly.len() < 3 || !free_area.is_finite() || free_area <= 0.0 {
        return ripples;
    }
    let clear_extents = ripple_clear_half_extents(inradius);
    let mut prev_area = free_area;
    let mut step = RIPPLE_FIRST_STEP;
    while ripples.len() < RIPPLE_MAX_COUNT && step <= RIPPLE_MAX_OFFSET + 1e-6 {
        let inset = inset_convex_polygon(poly, step);
        if inset.len() < 3 {
            break;
        }
        let area = polygon_stats(&inset).1;
        if !area.is_finite() || area < RIPPLE_MIN_AREA || area >= prev_area - 0.01 {
            break;
        }
        if let Some((hw, hh)) = clear_extents
            && !clear_box_fits_inside(&inset, visual_center, hw, hh)
        {
            break;
        }
        let container = ripples.last().map(Vec::as_slice).unwrap_or(poly);
        if !inset.iter().all(|&p| point_in_polygon(p, container)) {
            break;
        }
        ripples.push(inset);
        prev_area = area;
        step += RIPPLE_STEP;
    }
    ripples
}

fn polygon_inradius(poly: &[(f32, f32)], center: (f32, f32)) -> f32 {
    let mut min_dist = f32::INFINITY;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let len = dx.hypot(dy);
        if len < 1e-4 {
            continue;
        }
        let dist = ((center.1 - a.1) * dx - (center.0 - a.0) * dy).abs() / len;
        min_dist = min_dist.min(dist);
    }
    if min_dist.is_finite() { min_dist } else { 0.0 }
}

/// Horizontal width safe for text centered near `visual_center`.
///
/// The Chebyshev circle of radius `inradius` fits inside the convex cell, so
/// its horizontal diameter `2 * inradius` is no wider than the polygon's
/// horizontal chord through `visual_center`. Inset both ends by
/// `TEXT_SAFE_INSET` to clear the rim stroke and corner-fillet/anti-alias
/// edge: `safe_text_chord = max(0, 2 * (inradius - TEXT_SAFE_INSET))`.
fn safe_text_chord(inradius: f32) -> f32 {
    if !inradius.is_finite() || inradius <= 0.0 {
        return 0.0;
    }
    (2.0 * (inradius - TEXT_SAFE_INSET)).max(0.0)
}

fn fallback_inscribed_circle(poly: &[(f32, f32)], centroid: (f32, f32)) -> ((f32, f32), f32) {
    let mut center = centroid;
    if !center.0.is_finite() || !center.1.is_finite() || !point_in_polygon(center, poly) {
        if !poly.is_empty() {
            let n = poly.len() as f32;
            let (sx, sy) = poly
                .iter()
                .fold((0.0, 0.0), |(ax, ay), p| (ax + p.0, ay + p.1));
            let avg = (sx / n, sy / n);
            if avg.0.is_finite() && avg.1.is_finite() {
                center = avg;
            }
        }
        if !center.0.is_finite() || !center.1.is_finite() {
            center = (0.0, 0.0);
        }
    }
    let radius = polygon_inradius(poly, center).max(0.0);
    (center, if radius.is_finite() { radius } else { 0.0 })
}

/// Picks the stone's label center: the Chebyshev center unless the polygon's
/// area centroid is inside and preserves at least
/// `VISUAL_CENTER_CENTROID_RATIO` of the maximum inradius, keeping slightly
/// tapered strips and pills optically centered instead of drifting to one cap.
fn select_visual_center(poly: &[(f32, f32)], centroid: (f32, f32)) -> ((f32, f32), f32) {
    let (lp_center, lp_radius) = largest_inscribed_circle(poly, centroid);
    if lp_radius.is_finite()
        && lp_radius > 0.0
        && centroid.0.is_finite()
        && centroid.1.is_finite()
        && point_in_polygon(centroid, poly)
    {
        let centroid_radius = polygon_inradius(poly, centroid);
        if centroid_radius.is_finite()
            && centroid_radius >= lp_radius * VISUAL_CENTER_CENTROID_RATIO
        {
            return (centroid, centroid_radius);
        }
    }
    (lp_center, lp_radius)
}

/// Finds the Chebyshev center (center of the largest inscribed circle) of a
/// convex polygon and its inradius.
///
/// The problem is the linear program `max r` subject to
/// `n_i . center + r <= b_i` for each outward unit edge normal `n_i`. Its
/// optimum is attained at a vertex of the 3D feasible polyhedron, where three
/// edge constraints are tight, so we solve every edge triple in double
/// precision, keep candidate centers that lie inside the polygon, and rank
/// them by their true minimum edge distance. When several centers tie (for
/// example a wide rectangle), they are averaged together with the area
/// centroid so the result stays centered in the optimal center set and is
/// always at least as good as the centroid. Degenerate polygons fall back to
/// the centroid with radius 0.
fn largest_inscribed_circle(poly: &[(f32, f32)], centroid: (f32, f32)) -> ((f32, f32), f32) {
    if poly.len() < 3 {
        return fallback_inscribed_circle(poly, centroid);
    }
    let (signed_area, area, _) = polygon_stats(poly);
    if !signed_area.is_finite() || !area.is_finite() || area < 1e-4 {
        return fallback_inscribed_circle(poly, centroid);
    }
    let orient = if signed_area > 0.0 { 1.0_f64 } else { -1.0_f64 };

    let mut planes: Vec<(f64, f64, f64)> = Vec::with_capacity(poly.len());
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        if !a.0.is_finite() || !a.1.is_finite() || !b.0.is_finite() || !b.1.is_finite() {
            return fallback_inscribed_circle(poly, centroid);
        }
        min_x = min_x.min(a.0 as f64);
        max_x = max_x.max(a.0 as f64);
        min_y = min_y.min(a.1 as f64);
        max_y = max_y.max(a.1 as f64);
        let dx = b.0 as f64 - a.0 as f64;
        let dy = b.1 as f64 - a.1 as f64;
        let len = dx.hypot(dy);
        if len < 1e-7 {
            continue;
        }
        let nx = orient * dy / len;
        let ny = -orient * dx / len;
        let b_val = nx * a.0 as f64 + ny * a.1 as f64;
        if !nx.is_finite() || !ny.is_finite() || !b_val.is_finite() {
            return fallback_inscribed_circle(poly, centroid);
        }
        planes.push((nx, ny, b_val));
    }
    if planes.len() < 3 {
        return fallback_inscribed_circle(poly, centroid);
    }

    let scale = (max_x - min_x).max(max_y - min_y).max(1.0);
    let inside_tol = scale * 1e-5;

    let min_signed_distance = |x: f64, y: f64| -> f64 {
        planes
            .iter()
            .map(|(nx, ny, b)| b - nx * x - ny * y)
            .fold(f64::INFINITY, f64::min)
    };

    let mut candidates: Vec<(f64, f64, f64)> = Vec::new();
    let cx = centroid.0 as f64;
    let cy = centroid.1 as f64;
    if cx.is_finite() && cy.is_finite() {
        let r = min_signed_distance(cx, cy);
        if r.is_finite() && r >= -inside_tol {
            candidates.push((cx, cy, r));
        }
    }

    for i in 0..planes.len() {
        let (a1, b1, c1) = planes[i];
        for j in (i + 1)..planes.len() {
            let (a2, b2, c2) = planes[j];
            for &(a3, b3, c3) in planes.iter().skip(j + 1) {
                // Solve:
                //   a1 x + b1 y + r = c1
                //   a2 x + b2 y + r = c2
                //   a3 x + b3 y + r = c3
                let det = a1 * (b2 - b3) - b1 * (a2 - a3) + (a2 * b3 - a3 * b2);
                if det.abs() < 1e-12 {
                    continue;
                }
                let det_x = c1 * (b2 - b3) - b1 * (c2 - c3) + (c2 * b3 - c3 * b2);
                let det_y = a1 * (c2 - c3) - c1 * (a2 - a3) + (a2 * c3 - a3 * c2);
                let det_r =
                    a1 * (b2 * c3 - c2 * b3) - b1 * (a2 * c3 - c2 * a3) + c1 * (a2 * b3 - b2 * a3);
                let x = det_x / det;
                let y = det_y / det;
                let r = det_r / det;
                if !x.is_finite() || !y.is_finite() || !r.is_finite() || r < -inside_tol {
                    continue;
                }
                let min_dist = min_signed_distance(x, y);
                if min_dist.is_finite() && min_dist >= -inside_tol {
                    candidates.push((x, y, min_dist));
                }
            }
        }
    }

    if candidates.is_empty() {
        return fallback_inscribed_circle(poly, centroid);
    }

    let best_radius = candidates
        .iter()
        .map(|c| c.2)
        .fold(f64::NEG_INFINITY, f64::max);
    let tie_tol = 1e-3_f64.max(best_radius.abs() * 1e-3);
    let unique_tol = (scale * 1e-5).max(1e-5);
    let mut selected: Vec<(f64, f64)> = Vec::new();
    for &(x, y, r) in &candidates {
        if r >= best_radius - tie_tol
            && !selected
                .iter()
                .any(|(sx, sy)| (sx - x).hypot(sy - y) <= unique_tol)
        {
            selected.push((x, y));
        }
    }
    let mut center_f64 = if !selected.is_empty() {
        let count = selected.len() as f64;
        (
            selected.iter().map(|p| p.0).sum::<f64>() / count,
            selected.iter().map(|p| p.1).sum::<f64>() / count,
        )
    } else {
        (cx, cy)
    };
    let mut center = (center_f64.0 as f32, center_f64.1 as f32);
    let mut radius = polygon_inradius(poly, center);
    let centroid_radius = polygon_inradius(poly, centroid);

    // Keep the averaged center only when it preserves the optimum and remains
    // inside the polygon; otherwise use the best single LP candidate.
    let avg_dist = if center_f64.0.is_finite() && center_f64.1.is_finite() {
        min_signed_distance(center_f64.0, center_f64.1)
    } else {
        f64::NEG_INFINITY
    };
    if !radius.is_finite()
        || avg_dist < best_radius - tie_tol * 2.0
        || !point_in_polygon(center, poly)
    {
        let best = candidates
            .iter()
            .copied()
            .max_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
            .unwrap_or((cx, cy, 0.0));
        center_f64 = (best.0, best.1);
        center = (center_f64.0 as f32, center_f64.1 as f32);
        radius = polygon_inradius(poly, center);
    }

    // The Chebyshev radius can never be smaller than the centroid radius;
    // prefer the centroid on ties and guard against f32 rounding so callers
    // can rely on `inradius >= polygon_inradius(polygon, centroid)`.
    if !radius.is_finite() || !point_in_polygon(center, poly) || radius <= centroid_radius {
        center = centroid;
        radius = polygon_inradius(poly, centroid);
    }
    if !radius.is_finite() || radius < 0.0 {
        return fallback_inscribed_circle(poly, centroid);
    }
    (center, radius)
}

/// Tests whether a local `(x, y)` point lies inside the stone polygon.
pub(super) fn point_in_polygon(pt: (f32, f32), poly: &[(f32, f32)]) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let dy = yj - yi;
        let intersects =
            ((yi > pt.1) != (yj > pt.1)) && dy != 0.0 && (pt.0 < (xj - xi) * (pt.1 - yi) / dy + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

#[derive(Clone, Copy, Debug)]
struct RoundedCorner {
    start: (f32, f32),
    end: (f32, f32),
    center: (f32, f32),
    radius: f32,
    /// Signed sweep angle around `center` from `start` to `end`.
    sweep: f32,
}

#[derive(Clone, Copy, Debug)]
struct CubicArcSegment {
    end: (f32, f32),
    control_a: (f32, f32),
    control_b: (f32, f32),
}

#[derive(Clone, Copy)]
struct CornerAngles {
    active: bool,
    ux: f32,
    uy: f32,
    vx: f32,
    vy: f32,
    bx: f32,
    by: f32,
    sin_half: f32,
    cot_half: f32,
}

impl CornerAngles {
    fn inactive() -> Self {
        Self {
            active: false,
            ux: 0.0,
            uy: 0.0,
            vx: 0.0,
            vy: 0.0,
            bx: 0.0,
            by: 0.0,
            sin_half: 0.0,
            cot_half: 0.0,
        }
    }
}

fn rotate_vec(v: (f32, f32), angle: f32) -> (f32, f32) {
    let (sin, cos) = angle.sin_cos();
    (v.0 * cos - v.1 * sin, v.0 * sin + v.1 * cos)
}

/// Computes true circular fillet arcs tangent to both edges at every convex
/// corner of a polygon.
///
/// Corners start at `corner_radius`; only edges whose adjacent tangent cuts
/// `r_i * cot(a/2) + r_j * cot(b/2)` exceed `0.999 * edge_len` scale their two
/// endpoints down proportionally. Thus a single micro-chamfer edge cannot crush
/// unrelated large corners on the same stone, adjacent fillets never cross, and
/// every regular/unclamped corner keeps the full `corner_radius`. Reflex or
/// collinear vertices stay sharp, and orientation/winding does not affect the
/// result.
fn rounded_corners(poly: &[(f32, f32)], corner_radius: f32) -> Vec<Option<RoundedCorner>> {
    let n = poly.len();
    let mut result = vec![None; n];
    if n < 3 || !corner_radius.is_finite() || corner_radius <= 0.0 {
        return result;
    }
    let (signed_area, area, _) = polygon_stats(poly);
    if !signed_area.is_finite() || signed_area.abs() < 1e-6 || area < 1e-4 {
        return result;
    }
    let orient = signed_area.signum();
    let pi = std::f32::consts::PI;

    let mut angles = vec![CornerAngles::inactive(); n];
    for i in 0..n {
        let prev = poly[(i + n - 1) % n];
        let curr = poly[i];
        let next = poly[(i + 1) % n];
        let ux = prev.0 - curr.0;
        let uy = prev.1 - curr.1;
        let vx = next.0 - curr.0;
        let vy = next.1 - curr.1;
        let lu = ux.hypot(uy);
        let lv = vx.hypot(vy);
        if lu < 1e-5 || lv < 1e-5 || !lu.is_finite() || !lv.is_finite() {
            continue;
        }
        let u = (ux / lu, uy / lu);
        let v = (vx / lv, vy / lv);
        // Incoming travel direction is -u, outgoing is v. Convex vertices turn
        // in the same signed direction as the polygon area.
        let turn = (-u.0) * v.1 - (-u.1) * v.0;
        let convex = if orient > 0.0 {
            turn > 1e-5
        } else {
            turn < -1e-5
        };
        if !convex {
            continue;
        }
        let dot = (u.0 * v.0 + u.1 * v.1).clamp(-1.0, 1.0);
        let theta = dot.acos();
        if !theta.is_finite() || theta <= 1e-3 || theta >= pi - 1e-3 {
            continue;
        }
        let half = theta * 0.5;
        let (sin_half, cos_half) = half.sin_cos();
        if sin_half < 1e-4 {
            continue;
        }
        let cot_half = cos_half / sin_half;
        if !cot_half.is_finite() || cot_half <= 0.0 || cot_half > 1e5 {
            continue;
        }
        let bx = u.0 + v.0;
        let by = u.1 + v.1;
        let bl = bx.hypot(by);
        if bl < 1e-5 || !bl.is_finite() {
            continue;
        }
        angles[i] = CornerAngles {
            active: true,
            ux: u.0,
            uy: u.1,
            vx: v.0,
            vy: v.1,
            bx: bx / bl,
            by: by / bl,
            sin_half,
            cot_half,
        };
    }

    if !angles.iter().any(|angle| angle.active) {
        return result;
    }
    let mut radii = vec![corner_radius; n];
    for _ in 0..8 {
        let mut adjusted = false;
        for i in 0..n {
            let j = (i + 1) % n;
            let fi = if angles[i].active {
                angles[i].cot_half
            } else {
                0.0
            };
            let fj = if angles[j].active {
                angles[j].cot_half
            } else {
                0.0
            };
            let needed = if angles[i].active { radii[i] * fi } else { 0.0 }
                + if angles[j].active { radii[j] * fj } else { 0.0 };
            if needed <= 1e-6 {
                continue;
            }
            let ex = poly[j].0 - poly[i].0;
            let ey = poly[j].1 - poly[i].1;
            let edge_len = ex.hypot(ey);
            if !edge_len.is_finite() || edge_len < 1e-5 {
                if angles[i].active {
                    radii[i] = 0.0;
                }
                if angles[j].active {
                    radii[j] = 0.0;
                }
                adjusted = true;
                continue;
            }
            let limit = edge_len * 0.999;
            if needed > limit {
                let scale = limit / needed;
                if angles[i].active {
                    radii[i] *= scale;
                }
                if angles[j].active {
                    radii[j] *= scale;
                }
                adjusted = true;
            }
        }
        if !adjusted {
            break;
        }
    }

    for i in 0..n {
        let angle = angles[i];
        if !angle.active {
            continue;
        }
        let radius = radii[i];
        if !radius.is_finite() || radius < 1e-3 {
            continue;
        }
        let curr = poly[i];
        let prev = poly[(i + n - 1) % n];
        let next = poly[(i + 1) % n];
        let lu = (prev.0 - curr.0).hypot(prev.1 - curr.1);
        let lv = (next.0 - curr.0).hypot(next.1 - curr.1);
        let tangent_distance = radius * angle.cot_half;
        if !tangent_distance.is_finite()
            || tangent_distance <= 0.0
            || tangent_distance > lu + 1e-4
            || tangent_distance > lv + 1e-4
        {
            continue;
        }
        let start = (
            curr.0 + angle.ux * tangent_distance,
            curr.1 + angle.uy * tangent_distance,
        );
        let end = (
            curr.0 + angle.vx * tangent_distance,
            curr.1 + angle.vy * tangent_distance,
        );
        let center_distance = radius / angle.sin_half;
        if !center_distance.is_finite() {
            continue;
        }
        let center = (
            curr.0 + angle.bx * center_distance,
            curr.1 + angle.by * center_distance,
        );
        let rax = start.0 - center.0;
        let ray = start.1 - center.1;
        let rbx = end.0 - center.0;
        let rby = end.1 - center.1;
        let sweep = (rax * rby - ray * rbx).atan2(rax * rbx + ray * rby);
        if !sweep.is_finite() || sweep.abs() < 1e-3 {
            continue;
        }
        result[i] = Some(RoundedCorner {
            start,
            end,
            center,
            radius,
            sweep,
        });
    }
    result
}

/// Approximates a circular fillet arc with cubic Beziers of at most 90 degrees
/// each, using the circular-arc control-arm constant
/// `k = 4/3 * tan(sweep / 4)` per sub-arc. Control points preserve the exact
/// edge tangents at the arc endpoints.
fn arc_cubic_segments(corner: &RoundedCorner) -> Vec<CubicArcSegment> {
    let sweep_abs = corner.sweep.abs();
    if !sweep_abs.is_finite() || sweep_abs < 1e-6 || corner.radius <= 0.0 {
        return Vec::new();
    }
    let segments = ((sweep_abs / std::f32::consts::FRAC_PI_2).ceil() as usize).max(1);
    let step = corner.sweep / segments as f32;
    let arm = corner.radius * (4.0 / 3.0) * (step.abs() * 0.25).tan();
    let sign = if step >= 0.0 { 1.0 } else { -1.0 };
    let mut vec = (
        corner.start.0 - corner.center.0,
        corner.start.1 - corner.center.1,
    );
    let mut seg_start = corner.start;
    let mut out = Vec::with_capacity(segments);
    for seg_idx in 0..segments {
        let mut next_vec = rotate_vec(vec, step);
        if seg_idx + 1 == segments {
            next_vec = (
                corner.end.0 - corner.center.0,
                corner.end.1 - corner.center.1,
            );
        }
        let seg_end = (corner.center.0 + next_vec.0, corner.center.1 + next_vec.1);
        let r = corner.radius;
        let t_start = (sign * (-vec.1 / r), sign * (vec.0 / r));
        let t_end = (sign * (-next_vec.1 / r), sign * (next_vec.0 / r));
        let control_a = (seg_start.0 + arm * t_start.0, seg_start.1 + arm * t_start.1);
        let control_b = (seg_end.0 - arm * t_end.0, seg_end.1 - arm * t_end.1);
        out.push(CubicArcSegment {
            end: seg_end,
            control_a,
            control_b,
        });
        seg_start = seg_end;
        vec = next_vec;
    }
    out
}

fn path_point(pt: (f32, f32), origin: Point<Pixels>) -> Point<Pixels> {
    point(origin.x + px(pt.0), origin.y + px(pt.1))
}

/// Appends a circular-fillet closed contour of `poly` translated by `origin`
/// into `builder`. Uses the polygon's vertices as-is apart from exact
/// duplicate removal, so the drawn outline stays aligned with hit-testing and
/// ripple polygons; fill and rim callers get the identical contour.
pub(super) fn append_rounded_stone_path(
    poly: &[(f32, f32)],
    origin: Point<Pixels>,
    corner_radius: f32,
    builder: &mut PathBuilder,
) -> bool {
    let clean = dedupe_ring(poly, 1e-4);
    let n = clean.len();
    if n < 3 {
        return false;
    }
    let corners = rounded_corners(&clean, corner_radius);
    let mut started = false;
    let mut last_point = (0.0, 0.0);
    for i in 0..n {
        let start_pt = corners[i].map_or(clean[i], |c| c.start);
        if !started {
            builder.move_to(path_point(start_pt, origin));
            started = true;
        } else if (start_pt.0 - last_point.0).hypot(start_pt.1 - last_point.1) > 1e-3 {
            builder.line_to(path_point(start_pt, origin));
        }
        if let Some(corner) = corners[i] {
            for seg in arc_cubic_segments(&corner) {
                builder.cubic_bezier_to(
                    path_point(seg.end, origin),
                    path_point(seg.control_a, origin),
                    path_point(seg.control_b, origin),
                );
            }
            last_point = corner.end;
        } else {
            last_point = clean[i];
        }
    }
    if started {
        builder.close();
    }
    started
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cubic_eval(
        p0: (f32, f32),
        p1: (f32, f32),
        p2: (f32, f32),
        p3: (f32, f32),
        t: f32,
    ) -> (f32, f32) {
        let u = 1.0 - t;
        let w0 = u * u * u;
        let w1 = 3.0 * u * u * t;
        let w2 = 3.0 * u * t * t;
        let w3 = t * t * t;
        (
            p0.0 * w0 + p1.0 * w1 + p2.0 * w2 + p3.0 * w3,
            p0.1 * w0 + p1.1 * w1 + p2.1 * w2 + p3.1 * w3,
        )
    }

    fn signed_inside_distance(poly: &[(f32, f32)], p: (f32, f32)) -> f32 {
        let (signed_area, _, _) = polygon_stats(poly);
        if poly.len() < 3 || signed_area.abs() < 1e-9 {
            return f32::NEG_INFINITY;
        }
        let orient = signed_area.signum();
        let mut min_dist = f32::INFINITY;
        for i in 0..poly.len() {
            let a = poly[i];
            let b = poly[(i + 1) % poly.len()];
            let dx = b.0 - a.0;
            let dy = b.1 - a.1;
            let len = dx.hypot(dy);
            if len < 1e-6 {
                continue;
            }
            let nx = orient * dy / len;
            let ny = -orient * dx / len;
            let dist = nx * a.0 + ny * a.1 - (nx * p.0 + ny * p.1);
            min_dist = min_dist.min(dist);
        }
        min_dist
    }

    fn horizontal_chord(poly: &[(f32, f32)], y: f32) -> f32 {
        let mut xs = Vec::new();
        for i in 0..poly.len() {
            let a = poly[i];
            let b = poly[(i + 1) % poly.len()];
            let dy = b.1 - a.1;
            if dy.abs() < 1e-6 {
                continue;
            }
            if (a.1 - y) * (b.1 - y) <= 0.0 {
                let t = (y - a.1) / dy;
                if (0.0..=1.0).contains(&t) {
                    xs.push(a.0 + t * (b.0 - a.0));
                }
            }
        }
        if xs.len() < 2 {
            return 0.0;
        }
        let min_x = xs.iter().copied().fold(f32::INFINITY, f32::min);
        let max_x = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        (max_x - min_x).max(0.0)
    }

    fn sample_rounded_path(poly: &[(f32, f32)], corner_radius: f32) -> Vec<(f32, f32)> {
        let clean = dedupe_ring(poly, 1e-4);
        let corners = rounded_corners(&clean, corner_radius);
        let mut pts = Vec::new();
        for i in 0..clean.len() {
            let start = corners[i].map_or(clean[i], |c| c.start);
            pts.push(start);
            if let Some(corner) = corners[i] {
                let mut cur = corner.start;
                for seg in arc_cubic_segments(&corner) {
                    for step in 1..=8 {
                        let t = step as f32 / 8.0;
                        pts.push(cubic_eval(cur, seg.control_a, seg.control_b, seg.end, t));
                    }
                    cur = seg.end;
                }
            } else {
                pts.push(clean[i]);
            }
        }
        pts
    }

    fn assert_ripples_nested(poly: &[(f32, f32)], ripples: &[Vec<(f32, f32)>]) {
        let mut container: &[(f32, f32)] = poly;
        let mut prev_area = polygon_stats(poly).1;
        for ripple in ripples {
            assert!(ripple.len() >= 3);
            for &p in ripple {
                assert!(p.0.is_finite() && p.1.is_finite());
                assert!(
                    signed_inside_distance(poly, p) > 0.0,
                    "ripple vertex leaked outside free polygon: {p:?}"
                );
                assert!(
                    signed_inside_distance(container, p) > 0.0,
                    "ripple vertex did not strictly nest: {p:?}"
                );
            }
            let (signed_area, area, _) = polygon_stats(ripple);
            assert!(
                signed_area > 0.0,
                "ripple winding should normalize positive"
            );
            assert!(
                area >= RIPPLE_MIN_AREA - 1e-2,
                "ripple area {area} below floor"
            );
            assert!(area < prev_area, "ripple area {area} must be < {prev_area}");
            let n = ripple.len();
            for i in 0..n {
                let a = ripple[i];
                let b = ripple[(i + 1) % n];
                let next = ripple[(i + 2) % n];
                assert!(
                    (a.0 - b.0).hypot(a.1 - b.1) > 1e-3,
                    "duplicate ripple vertex"
                );
                let cross = (b.0 - a.0) * (next.1 - b.1) - (b.1 - a.1) * (next.0 - b.0);
                assert!(cross >= -1e-3, "ripple became non-convex: cross={cross}");
            }
            prev_area = area;
            container = ripple.as_slice();
        }
    }

    fn sample_inputs() -> Vec<VoronoiInput> {
        vec![
            VoronoiInput {
                id: "shell".into(),
                visual_weight: 5000.0,
                is_free: false,
            },
            VoronoiInput {
                id: "files".into(),
                visual_weight: 2800.0,
                is_free: false,
            },
            VoronoiInput {
                id: "dialogue".into(),
                visual_weight: 2400.0,
                is_free: false,
            },
            VoronoiInput {
                id: "tools".into(),
                visual_weight: 450.0,
                is_free: false,
            },
            VoronoiInput {
                id: "mcp".into(),
                visual_weight: 420.0,
                is_free: false,
            },
            VoronoiInput {
                id: "sys_rules".into(),
                visual_weight: 320.0,
                is_free: false,
            },
            VoronoiInput {
                id: "free".into(),
                visual_weight: 2000.0,
                is_free: true,
            },
        ]
    }

    #[test]
    fn computes_bounded_non_empty_cells_and_sand_ripples() {
        let cells = compute_weighted_voronoi(&sample_inputs(), 488.0, 226.0);
        assert_eq!(cells.len(), 7);
        for cell in &cells {
            assert!(cell.polygon.len() >= 3, "{} collapsed", cell.id);
            assert!(
                cell.inradius > 5.0,
                "{} too thin: {}",
                cell.id,
                cell.inradius
            );
            assert!(
                point_in_polygon(cell.centroid, &cell.polygon),
                "{}",
                cell.id
            );
            for &(x, y) in &cell.polygon {
                assert!((0.0..=488.0).contains(&x), "x out of bounds: {x}");
                assert!((0.0..=226.0).contains(&y), "y out of bounds: {y}");
            }
        }
        let shell_area = polygon_stats(&cells.iter().find(|c| c.id == "shell").unwrap().polygon).1;
        let tools_area = polygon_stats(&cells.iter().find(|c| c.id == "tools").unwrap().polygon).1;
        assert!(shell_area > tools_area * 3.0);

        let free = cells.iter().find(|c| c.id == "free").unwrap();
        assert!(
            !free.ripples.is_empty(),
            "free cell should render sand ripples"
        );
        let free_area = polygon_stats(&free.polygon).1;
        let mut prev_area = free_area;
        for ripple in &free.ripples {
            let area = polygon_stats(ripple).1;
            assert!(area < prev_area, "ripples must shrink strictly inward");
            prev_area = area;
        }
    }

    #[test]
    fn handles_single_and_tiny_inputs_without_panicking() {
        assert!(compute_weighted_voronoi(&[], 400.0, 200.0).is_empty());
        assert!(compute_weighted_voronoi(&sample_inputs(), 10.0, 10.0).is_empty());
        let single = compute_weighted_voronoi(
            &[VoronoiInput {
                id: "only".into(),
                visual_weight: 1.0,
                is_free: false,
            }],
            400.0,
            200.0,
        );
        assert_eq!(single.len(), 1);
        assert!(single[0].polygon.len() >= 4);
    }

    #[test]
    fn chebyshev_center_is_optimal_inside_and_not_worse_than_centroid() {
        let regular12: Vec<(f32, f32)> = (0..12)
            .map(|i| {
                let angle = std::f32::consts::TAU * i as f32 / 12.0;
                (100.0 + 80.0 * angle.cos(), 100.0 + 80.0 * angle.sin())
            })
            .collect();
        let regular10: Vec<(f32, f32)> = (0..10)
            .map(|i| {
                let angle = std::f32::consts::TAU * i as f32 / 10.0;
                (60.0 + 55.0 * angle.cos(), 70.0 + 55.0 * angle.sin())
            })
            .collect();
        let cases: Vec<(&str, Vec<(f32, f32)>)> = vec![
            ("triangle", vec![(0.0, 0.0), (120.0, 0.0), (0.0, 90.0)]),
            (
                "acute_triangle",
                vec![(0.0, 0.0), (140.0, 0.0), (30.0, 120.0)],
            ),
            (
                "thin_triangle",
                vec![(0.0, 0.0), (200.0, 0.0), (100.0, 4.0)],
            ),
            (
                "rectangle",
                vec![(0.0, 0.0), (240.0, 0.0), (240.0, 60.0), (0.0, 60.0)],
            ),
            (
                "tall_rect",
                vec![(0.0, 0.0), (40.0, 0.0), (40.0, 300.0), (0.0, 300.0)],
            ),
            ("regular12", regular12),
            ("regular10", regular10),
            (
                "tiny_square",
                vec![(0.0, 0.0), (0.05, 0.0), (0.05, 0.05), (0.0, 0.05)],
            ),
            (
                "extreme_sliver",
                vec![(0.0, 0.0), (500.0, 0.0), (500.0, 0.8), (0.0, 0.8)],
            ),
        ];
        for (name, poly) in &cases {
            let (_, area, centroid) = polygon_stats(poly);
            assert!(area > 0.0, "{name}");
            let centroid_radius = polygon_inradius(poly, centroid);
            let (center, radius) = largest_inscribed_circle(poly, centroid);
            assert!(
                center.0.is_finite() && center.1.is_finite(),
                "{name}: non-finite center {center:?}"
            );
            assert!(
                radius.is_finite() && radius >= 0.0,
                "{name}: bad radius {radius}"
            );
            assert!(
                radius + 1e-4 >= centroid_radius,
                "{name}: inradius {radius} < centroid radius {centroid_radius}"
            );
            assert!(
                point_in_polygon(center, poly),
                "{name}: visual center outside polygon {center:?}"
            );
            let radius_at_center = polygon_inradius(poly, center);
            assert!(
                (radius - radius_at_center).abs() < 1e-2,
                "{name}: reported radius {radius} != center distance {radius_at_center}"
            );
            let chord = horizontal_chord(poly, center.1);
            let safe = safe_text_chord(radius);
            assert!(safe.is_finite() && safe >= 0.0, "{name}");
            assert!(safe <= 2.0 * radius + 1e-4, "{name}");
            assert!(
                safe <= chord + 1e-2,
                "{name}: safe chord {safe} > polygon chord {chord}"
            );
        }

        let triangle = &cases[0].1;
        let (_, _, centroid) = polygon_stats(triangle);
        let (center, radius) = largest_inscribed_circle(triangle, centroid);
        assert!(radius > polygon_inradius(triangle, centroid) + 1.0);
        // Right triangle with legs 120 and 90: inradius 30, incenter (30, 30).
        assert!((radius - 30.0).abs() < 0.2, "triangle radius {radius}");
        assert!(
            (center.0 - 30.0).abs() < 0.2 && (center.1 - 30.0).abs() < 0.2,
            "triangle center {center:?}"
        );

        let rect = &cases[3].1;
        let (_, _, rect_centroid) = polygon_stats(rect);
        let (rect_center, rect_radius) = largest_inscribed_circle(rect, rect_centroid);
        assert!(
            (rect_radius - 30.0).abs() < 0.1,
            "rect radius {rect_radius}"
        );
        assert!(
            (rect_center.0 - 120.0).abs() < 1.0 && (rect_center.1 - 30.0).abs() < 0.1,
            "rect tie-breaker should stay centered: {rect_center:?}"
        );

        let gon = &cases[5].1;
        let (_, _, gon_centroid) = polygon_stats(gon);
        let (_, gon_radius) = largest_inscribed_circle(gon, gon_centroid);
        let expected_radius = 80.0 * (std::f32::consts::PI / 12.0).cos();
        assert!(
            (gon_radius - expected_radius).abs() < 0.3,
            "12-gon radius {gon_radius} vs {expected_radius}"
        );

        let reversed: Vec<(f32, f32)> = triangle.iter().rev().copied().collect();
        let (_, _, reversed_centroid) = polygon_stats(&reversed);
        let (reversed_center, reversed_radius) =
            largest_inscribed_circle(&reversed, reversed_centroid);
        assert!((reversed_radius - radius).abs() < 1e-2);
        assert!(
            (reversed_center.0 - center.0).abs() < 1e-2
                && (reversed_center.1 - center.1).abs() < 1e-2
        );
    }

    #[test]
    fn degenerate_polygons_are_safe_and_have_zero_safe_text_chord() {
        let collinear = vec![(0.0, 0.0), (10.0, 0.0), (20.0, 0.0)];
        let (_, area, centroid) = polygon_stats(&collinear);
        assert_eq!(area, 0.0);
        let (center, radius) = largest_inscribed_circle(&collinear, centroid);
        assert!(center.0.is_finite() && center.1.is_finite());
        assert!(radius.is_finite() && radius == 0.0);
        assert_eq!(safe_text_chord(radius), 0.0);

        let repeated = vec![(5.0, 5.0); 4];
        let (center, radius) = largest_inscribed_circle(&repeated, (5.0, 5.0));
        assert!(center.0.is_finite() && center.1.is_finite());
        assert_eq!(radius, 0.0);

        assert_eq!(safe_text_chord(-1.0), 0.0);
        assert_eq!(safe_text_chord(0.0), 0.0);
        assert_eq!(safe_text_chord(f32::NAN), 0.0);
        assert_eq!(safe_text_chord(f32::INFINITY), 0.0);
        assert_eq!(safe_text_chord(TEXT_SAFE_INSET), 0.0);
        assert!((safe_text_chord(10.0) - 12.0).abs() < 1e-6);
    }

    #[test]
    fn safe_text_chord_matches_cells_and_stays_within_geometry() {
        let cells = compute_weighted_voronoi(&sample_inputs(), 488.0, 226.0);
        assert_eq!(cells.len(), 7);
        for cell in &cells {
            assert!(cell.safe_text_chord.is_finite() && cell.safe_text_chord >= 0.0);
            assert_eq!(cell.safe_text_chord, safe_text_chord(cell.inradius));
            assert!(cell.safe_text_chord <= 2.0 * cell.inradius + 1e-4);
            let chord = horizontal_chord(&cell.polygon, cell.visual_center.1);
            assert!(
                cell.safe_text_chord <= chord + 1e-2,
                "{}: safe chord {} > horizontal chord {}",
                cell.id,
                cell.safe_text_chord,
                chord
            );
            if cell.inradius <= TEXT_SAFE_INSET {
                assert_eq!(cell.safe_text_chord, 0.0, "{}", cell.id);
            }
            assert!(cell.safe_text_chord <= cell.inradius * 2.0, "{}", cell.id);
        }
    }

    #[test]
    fn rounded_corners_are_tangent_circular_fillets() {
        let polys: Vec<(&str, Vec<(f32, f32)>)> = vec![
            (
                "square_pos",
                vec![(0.0, 0.0), (120.0, 0.0), (120.0, 90.0), (0.0, 90.0)],
            ),
            (
                "square_neg",
                vec![(0.0, 0.0), (0.0, 90.0), (120.0, 90.0), (120.0, 0.0)],
            ),
            (
                "acute_triangle",
                vec![(0.0, 0.0), (140.0, 0.0), (12.0, 52.0)],
            ),
            (
                "short_edge_rect",
                vec![(0.0, 0.0), (80.0, 0.0), (80.0, 6.0), (0.0, 6.0)],
            ),
            (
                "sliver_triangle",
                vec![(0.0, 0.0), (200.0, 0.0), (200.0, 1.5)],
            ),
        ];
        for (name, poly) in &polys {
            let n = poly.len();
            let corners = rounded_corners(poly, 15.0);
            let active: Vec<(usize, RoundedCorner)> = corners
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.map(|c| (i, c)))
                .collect();
            assert_eq!(
                active.len(),
                n,
                "{name}: expected every convex corner to be filleted"
            );
            let expect_uniform = *name != "sliver_triangle";
            let uniform_radius = active[0].1.radius;
            for (i, corner) in &active {
                let radius = corner.radius;
                assert!(radius.is_finite() && radius > 0.0, "{name}");
                assert!(radius <= 15.0 + 1e-4, "{name}: exceeded target radius");
                if expect_uniform {
                    assert!(
                        (radius - uniform_radius).abs() < 1e-5,
                        "{name}: inconsistent curvature radius"
                    );
                }
                let d_start =
                    (corner.start.0 - corner.center.0).hypot(corner.start.1 - corner.center.1);
                let d_end = (corner.end.0 - corner.center.0).hypot(corner.end.1 - corner.center.1);
                assert!((d_start - radius).abs() < 1e-3, "{name}");
                assert!((d_end - radius).abs() < 1e-3, "{name}");
                assert!(
                    point_in_polygon(corner.center, poly),
                    "{name}: fillet center outside polygon"
                );
                assert!(
                    signed_inside_distance(poly, corner.start).abs() < 1e-3,
                    "{name}: start tangent not on edge"
                );
                assert!(
                    signed_inside_distance(poly, corner.end).abs() < 1e-3,
                    "{name}: end tangent not on edge"
                );

                let vertex = poly[*i];
                let prev = poly[(*i + n - 1) % n];
                let next = poly[(*i + 1) % n];
                let in_len = (vertex.0 - prev.0).hypot(vertex.1 - prev.1);
                let out_len = (next.0 - vertex.0).hypot(next.1 - vertex.1);
                let in_dir = ((vertex.0 - prev.0) / in_len, (vertex.1 - prev.1) / in_len);
                let out_dir = ((next.0 - vertex.0) / out_len, (next.1 - vertex.1) / out_len);
                let segs = arc_cubic_segments(corner);
                assert!(!segs.is_empty(), "{name}");
                assert!(
                    (segs.last().unwrap().end.0 - corner.end.0)
                        .hypot(segs.last().unwrap().end.1 - corner.end.1)
                        < 1e-3
                );
                let first = segs[0];
                let start_tan = (
                    first.control_a.0 - corner.start.0,
                    first.control_a.1 - corner.start.1,
                );
                let start_tan_len = start_tan.0.hypot(start_tan.1);
                assert!(start_tan_len > 1e-6, "{name}");
                let start_dot = (start_tan.0 * in_dir.0 + start_tan.1 * in_dir.1) / start_tan_len;
                assert!(
                    start_dot > 0.999,
                    "{name}: start tangent not flush with incoming edge: {start_dot}"
                );
                let last = *segs.last().unwrap();
                let end_tan = (last.end.0 - last.control_b.0, last.end.1 - last.control_b.1);
                let end_tan_len = end_tan.0.hypot(end_tan.1);
                assert!(end_tan_len > 1e-6, "{name}");
                let end_dot = (end_tan.0 * out_dir.0 + end_tan.1 * out_dir.1) / end_tan_len;
                assert!(
                    end_dot > 0.999,
                    "{name}: end tangent not flush with outgoing edge: {end_dot}"
                );

                let mut cur = corner.start;
                for seg in &segs {
                    for step in 0..=8 {
                        let t = step as f32 / 8.0;
                        let p = cubic_eval(cur, seg.control_a, seg.control_b, seg.end, t);
                        let radial = (p.0 - corner.center.0).hypot(p.1 - corner.center.1);
                        let radial_tol = 0.02_f32.max(radius * 1e-3);
                        assert!(
                            (radial - radius).abs() < radial_tol,
                            "{name}: cubic deviates from circular radius: {radial} vs {radius}"
                        );
                        assert!(
                            signed_inside_distance(poly, p) >= -1e-2,
                            "{name}: rounded arc leaked outside polygon"
                        );
                    }
                    cur = seg.end;
                }
                assert!(
                    (cur.0 - corner.end.0).hypot(cur.1 - corner.end.1) < 1e-3,
                    "{name}: arc endpoints discontinuous"
                );
            }
            // Adjacent tangent cuts must never overlap on any edge.
            for i in 0..n {
                let j = (i + 1) % n;
                let edge_len = (poly[j].0 - poly[i].0).hypot(poly[j].1 - poly[i].1);
                let ti = corners[i].map_or(0.0, |c| {
                    (c.start.0 - poly[i].0).hypot(c.start.1 - poly[i].1)
                });
                let tj = corners[j].map_or(0.0, |c| {
                    (c.start.0 - poly[j].0).hypot(c.start.1 - poly[j].1)
                });
                assert!(
                    ti + tj <= edge_len + 1e-3,
                    "{name}: adjacent fillets overlapped on edge {i}: {ti} + {tj} > {edge_len}"
                );
            }
        }
        // A single short chamfer edge must not crush unrelated large corners.
        let chamfered = vec![
            (0.0, 0.0),
            (100.0, 0.0),
            (100.0, 80.0),
            (3.0, 80.0),
            (0.0, 77.0),
        ];
        let chamfer_corners = rounded_corners(&chamfered, 15.0);
        for idx in [0, 1, 2] {
            let r = chamfer_corners[idx].expect("large corner filleted").radius;
            assert!(
                (r - 15.0).abs() < 1e-4,
                "large corner {idx} was crushed to {r}"
            );
        }
    }

    #[test]
    fn rounded_path_handles_acute_short_edges_and_rejects_empty() {
        let origin = point(px(0.0), px(0.0));
        let cases: Vec<(&str, Vec<(f32, f32)>)> = vec![
            (
                "square",
                vec![(0.0, 0.0), (120.0, 0.0), (120.0, 90.0), (0.0, 90.0)],
            ),
            (
                "reversed_square",
                vec![(0.0, 0.0), (0.0, 90.0), (120.0, 90.0), (120.0, 0.0)],
            ),
            (
                "acute_triangle",
                vec![(0.0, 0.0), (160.0, 0.0), (160.0, 2.0)],
            ),
            (
                "short_edge",
                vec![(0.0, 0.0), (30.0, 0.0), (30.0, 3.0), (0.0, 3.0)],
            ),
            (
                "duplicate_vertices",
                vec![
                    (0.0, 0.0),
                    (0.0, 0.0),
                    (50.0, 0.0),
                    (50.0, 40.0),
                    (0.0, 40.0),
                ],
            ),
        ];
        for (name, poly) in &cases {
            let mut builder = PathBuilder::fill();
            assert!(
                append_rounded_stone_path(poly, origin, 15.0, &mut builder),
                "{name}"
            );
            assert!(builder.build().is_ok(), "{name}: invalid path");
            for p in sample_rounded_path(poly, 15.0) {
                assert!(
                    signed_inside_distance(poly, p) >= -1e-2,
                    "{name}: path point {p:?} outside polygon"
                );
            }
        }
        let mut builder = PathBuilder::fill();
        assert!(!append_rounded_stone_path(
            &[(0.0, 0.0), (10.0, 0.0)],
            origin,
            15.0,
            &mut builder
        ));
        let mut builder = PathBuilder::fill();
        assert!(!append_rounded_stone_path(
            &[(0.0, 0.0), (0.0, 0.0), (0.0, 0.0)],
            origin,
            15.0,
            &mut builder
        ));
    }

    #[test]
    fn inset_convex_polygon_clips_by_half_planes_both_windings() {
        let square = vec![(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)];
        let inset = inset_convex_polygon(&square, 10.0);
        assert_eq!(inset.len(), 4);
        let (signed, area, _) = polygon_stats(&inset);
        assert!(signed > 0.0);
        assert!((area - 6400.0).abs() < 1e-2, "area {area}");
        for &(x, y) in &inset {
            assert!((x - 10.0).abs() < 1e-2 || (x - 90.0).abs() < 1e-2, "x={x}");
            assert!((y - 10.0).abs() < 1e-2 || (y - 90.0).abs() < 1e-2, "y={y}");
        }
        let reversed: Vec<(f32, f32)> = square.iter().rev().copied().collect();
        let reversed_inset = inset_convex_polygon(&reversed, 10.0);
        assert_eq!(reversed_inset.len(), 4);
        assert!((polygon_stats(&reversed_inset).1 - 6400.0).abs() < 1e-2);
        assert!(inset_convex_polygon(&square, 60.0).is_empty());
        assert!(inset_convex_polygon(&square, -1.0).is_empty());

        let clipped = clip_poly_half_plane(&square, 1.0, 0.0, 30.0);
        assert_eq!(clipped.len(), 4);
        assert!((polygon_stats(&clipped).1 - 3000.0).abs() < 1e-2);
        assert!(clipped.iter().all(|p| p.0 <= 30.0 + 1e-3));
        assert!(clip_poly_half_plane(&square, 1.0, 0.0, -1.0).is_empty());
    }

    #[test]
    fn sand_ripples_are_nested_strict_half_plane_insets() {
        let cells = compute_weighted_voronoi(&sample_inputs(), 488.0, 226.0);
        let free = cells.iter().find(|c| c.id == "free").unwrap();
        assert!(!free.ripples.is_empty());
        assert_ripples_nested(&free.polygon, &free.ripples);
        for (idx, ripple) in free.ripples.iter().enumerate() {
            let expected_offset = RIPPLE_FIRST_STEP + idx as f32 * RIPPLE_STEP;
            let direct = inset_convex_polygon(&free.polygon, expected_offset);
            assert_eq!(direct.len(), ripple.len());
            assert!(
                (polygon_stats(ripple).1 - polygon_stats(&direct).1).abs() < 1e-3,
                "ripple {idx} is not a cumulative uniform offset"
            );
        }

        let tall = vec![(8.0, 8.0), (292.0, 8.0), (292.0, 392.0), (8.0, 392.0)];
        let wide = vec![(8.0, 8.0), (592.0, 8.0), (592.0, 66.0), (8.0, 66.0)];
        let narrow = vec![(200.0, 8.0), (292.0, 8.0), (292.0, 392.0), (200.0, 392.0)];
        for (name, poly) in [("tall", tall), ("wide", wide), ("narrow", narrow)] {
            let (_, _, cent) = polygon_stats(&poly);
            let (vcen, inr) = select_visual_center(&poly, cent);
            let ripples = build_sand_ripples(&poly, vcen, inr);
            assert!(!ripples.is_empty(), "{name}: expected ripples");
            assert_ripples_nested(&poly, &ripples);
            let reversed: Vec<(f32, f32)> = poly.iter().rev().copied().collect();
            let (_, _, rev_cent) = polygon_stats(&reversed);
            let (rev_vcen, rev_inr) = select_visual_center(&reversed, rev_cent);
            let reversed_ripples = build_sand_ripples(&reversed, rev_vcen, rev_inr);
            assert_eq!(
                reversed_ripples.len(),
                ripples.len(),
                "{name}: reverse winding"
            );
            for (a, b) in ripples.iter().zip(reversed_ripples.iter()) {
                assert!(
                    (polygon_stats(a).1 - polygon_stats(b).1).abs() < 1.0,
                    "{name}: winding changed inset area"
                );
            }
        }

        let tiny = vec![(0.0, 0.0), (30.0, 0.0), (30.0, 20.0), (0.0, 20.0)];
        let (_, _, tiny_cent) = polygon_stats(&tiny);
        let (tiny_vcen, tiny_inr) = select_visual_center(&tiny, tiny_cent);
        assert!(build_sand_ripples(&tiny, tiny_vcen, tiny_inr).is_empty());
        assert!(build_sand_ripples(&[(0.0, 0.0), (1.0, 0.0)], (0.0, 0.0), 0.0).is_empty());
    }

    fn assert_garden_cells(items: &[VoronoiInput], width: f32, height: f32) {
        let cells = compute_weighted_voronoi(items, width, height);
        assert_eq!(cells.len(), items.len(), "size {width}x{height}");
        let mut total_area = 0.0;
        for cell in &cells {
            assert!(
                cell.polygon.len() >= 3,
                "{} collapsed at {width}x{height}",
                cell.id
            );
            let (_, area, _) = polygon_stats(&cell.polygon);
            assert!(area > 20.0, "{} area {area} at {width}x{height}", cell.id);
            assert!(
                cell.inradius > 0.0,
                "{} inradius {} at {width}x{height}",
                cell.id,
                cell.inradius
            );
            assert!(
                cell.visual_center.0.is_finite() && cell.visual_center.1.is_finite(),
                "{}",
                cell.id
            );
            assert!(cell.safe_text_chord.is_finite() && cell.safe_text_chord >= 0.0);
            assert_eq!(cell.safe_text_chord, safe_text_chord(cell.inradius));
            let centroid_radius = polygon_inradius(&cell.polygon, cell.centroid);
            assert!(
                cell.inradius + 1e-4 >= centroid_radius,
                "{}: inradius {} < centroid radius {}",
                cell.id,
                cell.inradius,
                centroid_radius
            );
            assert!(
                point_in_polygon(cell.centroid, &cell.polygon),
                "{} centroid outside",
                cell.id
            );
            assert!(
                point_in_polygon(cell.visual_center, &cell.polygon),
                "{} visual center outside",
                cell.id
            );
            for &(x, y) in &cell.polygon {
                assert!(
                    x >= OUTER_PAD - 1e-2
                        && x <= width - OUTER_PAD + 1e-2
                        && y >= OUTER_PAD - 1e-2
                        && y <= height - OUTER_PAD + 1e-2,
                    "{} vertex ({x}, {y}) outside {width}x{height}",
                    cell.id
                );
            }
            let chord = horizontal_chord(&cell.polygon, cell.visual_center.1);
            assert!(cell.safe_text_chord <= 2.0 * cell.inradius + 1e-4);
            assert!(
                cell.safe_text_chord <= chord + 1e-2,
                "{} safe chord {} > chord {}",
                cell.id,
                cell.safe_text_chord,
                chord
            );
            if cell.is_free {
                assert_ripples_nested(&cell.polygon, &cell.ripples);
            } else {
                assert!(cell.ripples.is_empty(), "{}", cell.id);
            }
            total_area += area;
        }
        let inner_area = (width - OUTER_PAD * 2.0).max(0.0) * (height - OUTER_PAD * 2.0).max(0.0);
        assert!(
            total_area <= inner_area + 1.0,
            "cells overlap bounds: {total_area} > {inner_area}"
        );
        for (i, cell) in cells.iter().enumerate() {
            for (j, other) in cells.iter().enumerate() {
                if i != j {
                    assert!(
                        !point_in_polygon(cell.visual_center, &other.polygon),
                        "{} center inside {}",
                        cell.id,
                        other.id
                    );
                }
            }
        }
        let again = compute_weighted_voronoi(items, width, height);
        assert_eq!(cells, again, "non-deterministic output");
    }

    #[test]
    fn handles_panel_aspect_ratios_extreme_weights_and_stone_counts() {
        let sizes = [
            (300.0, 226.0),
            (300.0, 400.0),
            (488.0, 226.0),
            (900.0, 300.0),
            (1200.0, 226.0),
            (1200.0, 400.0),
        ];
        let sample = sample_inputs();
        for (width, height) in sizes {
            assert_garden_cells(&sample, width, height);
        }

        let weight_ladder = [10000.0, 2400.0, 900.0, 300.0, 120.0, 60.0, 30.0, 12.0, 5.0];
        for count in 2..=9 {
            let mut items: Vec<VoronoiInput> = (0..count)
                .map(|i| VoronoiInput {
                    id: format!("s{i}"),
                    visual_weight: weight_ladder[i],
                    is_free: false,
                })
                .collect();
            assert_garden_cells(&items, 488.0, 226.0);
            if (3..=8).contains(&count) {
                items.push(VoronoiInput {
                    id: "free".into(),
                    visual_weight: 500.0,
                    is_free: true,
                });
                assert_garden_cells(&items, 300.0, 400.0);
            }
        }

        let mut extreme = vec![VoronoiInput {
            id: "huge".into(),
            visual_weight: 1.0e9,
            is_free: false,
        }];
        for i in 0..8 {
            extreme.push(VoronoiInput {
                id: format!("pebble{i}"),
                visual_weight: 0.001,
                is_free: false,
            });
        }
        extreme.push(VoronoiInput {
            id: "free".into(),
            visual_weight: 1.0e5,
            is_free: true,
        });
        assert_garden_cells(&extreme, 488.0, 226.0);
        assert_garden_cells(&extreme, 300.0, 400.0);

        let only_free = vec![VoronoiInput {
            id: "free".into(),
            visual_weight: 100.0,
            is_free: true,
        }];
        assert_garden_cells(&only_free, 400.0, 220.0);
        let single = vec![VoronoiInput {
            id: "only".into(),
            visual_weight: 1.0,
            is_free: false,
        }];
        assert_garden_cells(&single, 400.0, 200.0);

        for (width, height) in [
            (0.0, 200.0),
            (400.0, 0.0),
            (10.0, 10.0),
            (31.0, 100.0),
            (300.0, 31.0),
        ] {
            assert!(compute_weighted_voronoi(&sample, width, height).is_empty());
        }
    }

    #[test]
    fn free_stays_in_upper_right_pocket_across_sizes_and_counts() {
        let corner_dist = |poly: &[(f32, f32)], width: f32| -> f32 {
            let corner = (width - OUTER_PAD, OUTER_PAD);
            poly.iter()
                .map(|p| (p.0 - corner.0).hypot(p.1 - corner.1))
                .fold(f32::INFINITY, f32::min)
        };
        let panel_weights = |items: &[(&str, u64)], free_share: f32| -> Vec<VoronoiInput> {
            let mut out: Vec<VoronoiInput> = items
                .iter()
                .map(|(id, tokens)| VoronoiInput {
                    id: (*id).into(),
                    visual_weight: (*tokens as f32).powf(0.76),
                    is_free: false,
                })
                .collect();
            let active_sum: f32 = out.iter().map(|i| i.visual_weight).sum();
            out.push(VoronoiInput {
                id: "free".into(),
                visual_weight: active_sum * (free_share / (1.0 - free_share)),
                is_free: true,
            });
            out
        };
        let full = [
            ("shell", 2700),
            ("files", 4400),
            ("dialogue", 4700),
            ("tools", 2000),
            ("mcp", 1300),
            ("sys_rules", 5500),
        ];
        let full_inputs = panel_weights(&full, 0.17);
        let two_active = panel_weights(&[("dialogue", 210), ("sys_rules", 190)], 0.17);
        let one_active = panel_weights(&[("sys_rules", 5500)], 0.17);
        let near_full = panel_weights(&full, 0.06);

        let sizes = [
            (268.0, 226.0),
            (300.0, 226.0),
            (328.0, 226.0),
            (360.0, 226.0),
            (488.0, 226.0),
            (430.0, 540.0),
            (900.0, 300.0),
        ];
        for (name, inputs) in [
            ("full", &full_inputs),
            ("two_active", &two_active),
            ("one_active", &one_active),
            ("near_full", &near_full),
        ] {
            for (width, height) in sizes {
                let cells = compute_weighted_voronoi(inputs, width, height);
                let free = cells.iter().find(|c| c.is_free).expect("free cell");
                let free_corner = corner_dist(&free.polygon, width);
                for other in cells.iter().filter(|c| !c.is_free) {
                    let other_corner = corner_dist(&other.polygon, width);
                    assert!(
                        free_corner <= other_corner + 1e-2,
                        "{name} {width}x{height}: {} owns upper-right corner ({other_corner:.1} < {free_corner:.1})",
                        other.id
                    );
                    assert!(
                        !(other.centroid.0 > free.centroid.0 + 1.0
                            && other.centroid.1 < free.centroid.1 - 1.0),
                        "{name} {width}x{height}: {} drifted upper-right of free ({:?} vs {:?})",
                        other.id,
                        other.centroid,
                        free.centroid
                    );
                }
            }
        }
    }

    #[test]
    fn sand_ripples_cap_count_and_respect_center_clear_zone() {
        let full = vec![
            VoronoiInput {
                id: "shell".into(),
                visual_weight: 2700.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "files".into(),
                visual_weight: 4400.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "dialogue".into(),
                visual_weight: 4700.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "tools".into(),
                visual_weight: 2000.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "mcp".into(),
                visual_weight: 1300.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "sys_rules".into(),
                visual_weight: 5500.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "free".into(),
                visual_weight: 560.0,
                is_free: true,
            },
        ];
        for (width, height, expect_nonempty) in [
            (488.0, 226.0, true),
            (430.0, 540.0, true),
            (328.0, 226.0, true),
            (268.0, 226.0, true),
        ] {
            let cells = compute_weighted_voronoi(&full, width, height);
            let free = cells.iter().find(|c| c.is_free).expect("free cell");
            assert!(
                free.ripples.len() <= RIPPLE_MAX_COUNT,
                "{width}x{height}: {} ripples exceed cap {RIPPLE_MAX_COUNT}",
                free.ripples.len()
            );
            if expect_nonempty {
                assert!(
                    !free.ripples.is_empty(),
                    "{width}x{height}: expected ripples on free stone (inradius={})",
                    free.inradius
                );
            }
            assert_ripples_nested(&free.polygon, &free.ripples);
            if let Some((hw, hh)) = ripple_clear_half_extents(free.inradius) {
                for (idx, ripple) in free.ripples.iter().enumerate() {
                    assert!(
                        clear_box_fits_inside(ripple, free.visual_center, hw, hh),
                        "{width}x{height}: ripple {idx} enters label clear-zone ({hw}, {hh}) around {:?}",
                        free.visual_center
                    );
                }
            }
        }
    }

    #[test]
    fn additive_floor_preserves_rank_ordering_under_extreme_skew() {
        // IDs run in reverse alphabetical order relative to weights so an
        // alphabetical tie-break on a flat clamp immediately fails.
        let skewed = vec![
            VoronoiInput {
                id: "z_shell".into(),
                visual_weight: 250_000.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "y_files".into(),
                visual_weight: 1800.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "x_tools".into(),
                visual_weight: 1200.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "w_dialogue".into(),
                visual_weight: 900.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "b_mcp".into(),
                visual_weight: 650.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "a_sys_rules".into(),
                visual_weight: 300.0_f32.powf(0.76),
                is_free: false,
            },
        ];
        let cells = compute_weighted_voronoi(&skewed, 488.0, 226.0);
        let area_of = |id: &str| {
            let cell = cells.iter().find(|c| c.id == id).expect(id);
            let (_, area, _) = polygon_stats(&cell.polygon);
            assert!(area > 20.0, "{id} collapsed: area={area}");
            area
        };
        let ordered = [
            "z_shell",
            "y_files",
            "x_tools",
            "w_dialogue",
            "b_mcp",
            "a_sys_rules",
        ];
        for pair in ordered.windows(2) {
            let larger = area_of(pair[0]);
            let smaller = area_of(pair[1]);
            assert!(
                larger > smaller,
                "rank inversion: {} ({larger:.1}) <= {} ({smaller:.1})",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn visual_center_stays_centered_on_slightly_tapered_strips_and_pills() {
        let tall_tapered = vec![(0.0, 0.0), (48.0, 0.0), (49.0, 220.0), (0.0, 220.0)];
        let (_, _, tall_cent) = polygon_stats(&tall_tapered);
        let (tall_vcen, tall_inr) = select_visual_center(&tall_tapered, tall_cent);
        assert!(
            (tall_vcen.1 - tall_cent.1).abs() < 1.0,
            "tall tapered strip jammed label at y={} instead of centroid y={}",
            tall_vcen.1,
            tall_cent.1
        );
        assert!(tall_inr >= polygon_inradius(&tall_tapered, tall_cent) - 1e-4);

        let wide_tapered = vec![(0.0, 0.0), (110.0, 0.0), (110.0, 42.0), (0.0, 40.0)];
        let (_, _, wide_cent) = polygon_stats(&wide_tapered);
        let (wide_vcen, wide_inr) = select_visual_center(&wide_tapered, wide_cent);
        assert!(
            (wide_vcen.0 - wide_cent.0).abs() < 1.0,
            "wide tapered pill jammed label at x={} instead of centroid x={}",
            wide_vcen.0,
            wide_cent.0
        );
        assert!(wide_inr >= polygon_inradius(&wide_tapered, wide_cent) - 1e-4);

        let mcp_scene = vec![
            VoronoiInput {
                id: "shell".into(),
                visual_weight: 2700.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "files".into(),
                visual_weight: 4400.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "dialogue".into(),
                visual_weight: 4700.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "tools".into(),
                visual_weight: 2000.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "mcp".into(),
                visual_weight: 1300.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "sys_rules".into(),
                visual_weight: 5500.0_f32.powf(0.76),
                is_free: false,
            },
            VoronoiInput {
                id: "free".into(),
                visual_weight: 560.0,
                is_free: true,
            },
        ];
        let cells = compute_weighted_voronoi(&mcp_scene, 268.0, 226.0);
        let mcp = cells.iter().find(|c| c.id == "mcp").expect("mcp stone");
        assert!(
            (mcp.visual_center.0 - mcp.centroid.0).abs() < 5.0,
            "mcp label drifted off-center: {:?} vs centroid {:?}",
            mcp.visual_center,
            mcp.centroid
        );
    }
}
