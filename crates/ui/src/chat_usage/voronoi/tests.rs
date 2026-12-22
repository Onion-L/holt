//! Voronoi geometry tests: the weighted cells, their rounding, the sand
//! ripples, the visual center and the panel aspect ratios they hold up in.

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
    let (reversed_center, reversed_radius) = largest_inscribed_circle(&reversed, reversed_centroid);
    assert!((reversed_radius - radius).abs() < 1e-2);
    assert!(
        (reversed_center.0 - center.0).abs() < 1e-2 && (reversed_center.1 - center.1).abs() < 1e-2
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
