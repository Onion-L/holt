//! Garden tests: the stone label layout inside its cell, the tooltip's
//! placement near the panel edges, and the share text against zero usage and
//! an unknown window.

use super::*;

#[test]
fn stone_label_layouts_stay_inside_cells_and_use_safe_text_chord() {
    let inputs = vec![
        voronoi::VoronoiInput {
            id: "shell".into(),
            visual_weight: 5000.0,
            is_free: false,
        },
        voronoi::VoronoiInput {
            id: "files".into(),
            visual_weight: 2800.0,
            is_free: false,
        },
        voronoi::VoronoiInput {
            id: "dialogue".into(),
            visual_weight: 2400.0,
            is_free: false,
        },
        voronoi::VoronoiInput {
            id: "tools".into(),
            visual_weight: 450.0,
            is_free: false,
        },
        voronoi::VoronoiInput {
            id: "mcp".into(),
            visual_weight: 420.0,
            is_free: false,
        },
        voronoi::VoronoiInput {
            id: "sys_rules".into(),
            visual_weight: 320.0,
            is_free: false,
        },
        voronoi::VoronoiInput {
            id: "free".into(),
            visual_weight: 2000.0,
            is_free: true,
        },
    ];
    for (w, h) in [
        (488.0, 226.0),
        (300.0, 226.0),
        (900.0, 260.0),
        (240.0, 160.0),
    ] {
        let cells = voronoi::compute_weighted_voronoi(&inputs, w, h);
        assert!(!cells.is_empty());
        let mut any_label = false;
        for cell in &cells {
            for glyph in [StoneGlyph::Solid, StoneGlyph::None] {
                let Some(layout) = stone_label_layout(cell, glyph) else {
                    continue;
                };
                any_label = true;
                assert!(layout.box_width > 0.0);
                assert!(layout.box_width <= LABEL_MAX_WIDTH + 0.001);
                assert!(layout.box_width <= cell.safe_text_chord + 0.001);
                assert!(cell.inradius >= TOKENS_LABEL_MIN_INRADIUS);
                match layout.tier {
                    LabelTier::Full => assert!(cell.inradius >= FULL_LABEL_MIN_INRADIUS),
                    LabelTier::Compact => assert!(cell.inradius >= COMPACT_LABEL_MIN_INRADIUS),
                    LabelTier::TokensOnly => {}
                }
                let height = match layout.tier {
                    LabelTier::Full => 32.0,
                    LabelTier::Compact => 28.0,
                    LabelTier::TokensOnly => 13.0,
                };
                let left = layout.center_x - layout.box_width / 2.0;
                let right = layout.center_x + layout.box_width / 2.0;
                let top = layout.top;
                let bottom = layout.top + height;
                for corner in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                    assert!(
                        voronoi::point_in_polygon(corner, &cell.polygon),
                        "{} label {:?} corner {corner:?} escapes at {w}x{h}",
                        cell.id,
                        layout.tier,
                    );
                }
                if let Some((gx, gy)) = layout.glyph_center {
                    assert!(cell.inradius >= GLYPH_MIN_INRADIUS);
                    assert!(voronoi::point_in_polygon((gx, gy), &cell.polygon));
                    assert!(glyph != StoneGlyph::None);
                }
            }
        }
        assert!(any_label, "expected at least one label at {w}x{h}");
    }
    let tiny = voronoi::VoronoiCell {
        id: "tiny".into(),
        is_free: false,
        polygon: vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)],
        ripples: Vec::new(),
        centroid: (5.0, 5.0),
        visual_center: (5.0, 5.0),
        inradius: 2.0,
        safe_text_chord: 0.0,
    };
    assert!(stone_label_layout(&tiny, StoneGlyph::Solid).is_none());
}

#[test]
fn tooltip_placement_clamps_inside_panel_and_respects_narrow_width() {
    for width in [300.0, 520.0, 900.0] {
        let placement = tooltip_placement((width / 2.0, 100.0), width, 226.0).unwrap();
        assert_eq!(placement.width, TOOLTIP_MAX_WIDTH);
        assert!(placement.left >= 8.0 - 0.001);
        assert!(placement.left + placement.width <= width - 8.0 + 0.001);
        assert!(placement.right >= 8.0 - 0.001);
    }
    let right_edge = tooltip_placement((460.0, 170.0), 520.0, 226.0).unwrap();
    assert!(right_edge.align_right);
    assert!(right_edge.right > 0.0);
    assert!(right_edge.top + TOOLTIP_HEIGHT <= 170.0);
    let tight = tooltip_placement((150.0, 113.0), 200.0, 226.0).unwrap();
    assert_eq!(tight.width, 184.0);
    assert!(!tight.align_right);
    assert!(tight.left >= 8.0 - 0.001);
    assert!(tight.left + tight.width <= 200.0 - 8.0 + 0.001);
    for anchor in [
        (0.0, 0.0),
        (520.0, 0.0),
        (0.0, 226.0),
        (520.0, 226.0),
        (260.0, 113.0),
    ] {
        let placement = tooltip_placement(anchor, 520.0, 226.0).unwrap();
        assert!(placement.left >= 8.0 - 0.001);
        assert!(placement.left + placement.width <= 520.0 - 8.0 + 0.001);
        assert!(placement.top >= 8.0 - 0.001);
        assert!(placement.top + TOOLTIP_HEIGHT <= 226.0 - 8.0 + 0.001);
    }
    assert!(tooltip_placement((45.0, 40.0), 90.0, 80.0).is_none());
    let short = tooltip_placement((100.0, 50.0), 300.0, 50.0).unwrap();
    assert_eq!(short.top, 0.0);
}

#[test]
fn tooltip_share_text_guards_zero_usage_and_unknown_window() {
    let _locale = crate::i18n::tests::locale_lock();
    assert_eq!(share_percent_label(0, 0), "0%");
    let free = GardenStone {
        id: "free".into(),
        title: "Free".into(),
        short: "Free".into(),
        tokens: 250,
        fill: gpui::transparent_black(),
        rim: gpui::transparent_black(),
        dot: gpui::transparent_black(),
        glyph: StoneGlyph::None,
        hint: String::new(),
        is_free: true,
        visual_weight: 1.0,
    };
    assert_eq!(stone_share_text(&free, 0, Some(1000)), "25% free");
    assert_eq!(stone_share_text(&free, 0, None), "— free");
    assert_eq!(stone_share_text(&free, 0, Some(0)), "— free");
    let used = GardenStone {
        id: "shell".into(),
        is_free: false,
        tokens: 0,
        ..free
    };
    let text = stone_share_text(&used, 0, None);
    assert!(text.contains("0%"), "{text}");
    assert!(!text.contains("NaN"), "{text}");
}
