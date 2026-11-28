//! The sides of a rounded border whose sides differ in color, painted as React
//! Native paints them: each side is the part of the border ring between the
//! lines that join the box's outer corners to its inner corners, and the ring
//! follows the corner radii.
//!
//! A border whose sides share one color is painted by GPUI's quad, which this
//! does not replace.

use gpui::{point, px, Bounds, FillOptions, FillRule, Path, PathBuilder, PathStyle, Pixels, Point};

/// Corner radii, clockwise from the top left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Radii {
    pub tl: f32,
    pub tr: f32,
    pub br: f32,
    pub bl: f32,
}

/// Side widths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Widths {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// A side of the box, in `border_colors` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Left = 0,
    Top = 1,
    Right = 2,
    Bottom = 3,
}

const SIDES: [Side; 4] = [Side::Left, Side::Top, Side::Right, Side::Bottom];

/// Whether a border is painted side by side here rather than as one quad: it
/// is rounded, solid, and its visible sides do not all share one color.
pub(crate) fn paints_sides(colors: [u32; 4], widths: Widths, radii: Radii, solid: bool) -> bool {
    let rounded = radii.tl > 0.0 || radii.tr > 0.0 || radii.br > 0.0 || radii.bl > 0.0;
    let mut visible = SIDES
        .iter()
        .filter(|side| width_of(widths, **side) > 0.0)
        .map(|side| colors[*side as usize]);
    let Some(first) = visible.next() else {
        return false;
    };
    rounded && solid && visible.any(|color| color != first)
}

/// The outline of each side with a color, in the box's own coordinates, as
/// polygons: the outer contour of the side, and the inner one it is cut by.
pub(crate) fn side_outlines(
    size: (f32, f32),
    widths: Widths,
    radii: Radii,
    colors: [u32; 4],
) -> Vec<(Side, Vec<(f32, f32)>, Vec<(f32, f32)>)> {
    let (w, h) = size;
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let radii = clamp_radii(w, h, radii);
    let outer = rounded_rect(0.0, 0.0, w, h, outer_corners(radii));
    let inner_w = w - widths.left - widths.right;
    let inner_h = h - widths.top - widths.bottom;
    let inner = (inner_w > 0.0 && inner_h > 0.0).then(|| {
        rounded_rect(
            widths.left,
            widths.top,
            widths.left + inner_w,
            widths.top + inner_h,
            inner_corners(radii, widths),
        )
    });
    SIDES
        .iter()
        .filter(|side| colors[**side as usize] != 0 && width_of(widths, **side) > 0.0)
        .filter_map(|side| {
            let planes = wedge(*side, w, h, widths);
            let outer = clip(&outer, &planes);
            if outer.len() < 3 {
                return None;
            }
            let inner = inner
                .as_ref()
                .map(|inner| clip(inner, &planes))
                .filter(|inner| inner.len() >= 3)
                .unwrap_or_default();
            Some((*side, outer, inner))
        })
        .collect()
}

/// Each side's path, placed at `bounds.origin`, with the color it paints.
pub(crate) fn side_paths(
    bounds: Bounds<Pixels>,
    widths: Widths,
    radii: Radii,
    colors: [u32; 4],
) -> Vec<(Path<Pixels>, u32)> {
    let origin = bounds.origin;
    side_outlines(
        (f32::from(bounds.size.width), f32::from(bounds.size.height)),
        widths,
        radii,
        colors,
    )
    .into_iter()
    .filter_map(|(side, outer, inner)| {
        let mut builder = PathBuilder::fill().with_style(PathStyle::Fill(
            FillOptions::default().with_fill_rule(FillRule::EvenOdd),
        ));
        for contour in [&outer, &inner] {
            let mut points = contour.iter().map(|(x, y)| at(origin, *x, *y));
            let Some(first) = points.next() else {
                continue;
            };
            builder.move_to(first);
            for point in points {
                builder.line_to(point);
            }
            builder.close();
        }
        builder
            .build()
            .ok()
            .map(|path| (path, colors[side as usize]))
    })
    .collect()
}

fn at(origin: Point<Pixels>, x: f32, y: f32) -> Point<Pixels> {
    point(origin.x + px(x), origin.y + px(y))
}

fn width_of(widths: Widths, side: Side) -> f32 {
    match side {
        Side::Left => widths.left,
        Side::Top => widths.top,
        Side::Right => widths.right,
        Side::Bottom => widths.bottom,
    }
}

/// Radii scaled down together until adjacent ones fit along every side.
fn clamp_radii(w: f32, h: f32, r: Radii) -> Radii {
    let fit = |length: f32, a: f32, b: f32| {
        if a + b > length {
            length / (a + b)
        } else {
            1.0
        }
    };
    let f = fit(w, r.tl, r.tr)
        .min(fit(w, r.bl, r.br))
        .min(fit(h, r.tl, r.bl))
        .min(fit(h, r.tr, r.br));
    Radii {
        tl: r.tl * f,
        tr: r.tr * f,
        br: r.br * f,
        bl: r.bl * f,
    }
}

/// Elliptical corner radii (x, y), clockwise from the top left.
type Corners = [(f32, f32); 4];

fn outer_corners(r: Radii) -> Corners {
    [(r.tl, r.tl), (r.tr, r.tr), (r.br, r.br), (r.bl, r.bl)]
}

/// The inner edge of the ring: each corner's radius less the widths of the
/// sides that meet there.
fn inner_corners(r: Radii, w: Widths) -> Corners {
    let inset = |radius: f32, side: f32| (radius - side).max(0.0);
    [
        (inset(r.tl, w.left), inset(r.tl, w.top)),
        (inset(r.tr, w.right), inset(r.tr, w.top)),
        (inset(r.br, w.right), inset(r.br, w.bottom)),
        (inset(r.bl, w.left), inset(r.bl, w.bottom)),
    ]
}

/// A rounded rectangle as a clockwise polygon.
fn rounded_rect(x0: f32, y0: f32, x1: f32, y1: f32, corners: Corners) -> Vec<(f32, f32)> {
    use std::f32::consts::{FRAC_PI_2, PI};
    // Corner centers and the angle each arc starts at, clockwise from the top left.
    let [tl, tr, br, bl] = corners;
    let arcs = [
        ((x0 + tl.0, y0 + tl.1), tl, PI),
        ((x1 - tr.0, y0 + tr.1), tr, PI + FRAC_PI_2),
        ((x1 - br.0, y1 - br.1), br, 0.0),
        ((x0 + bl.0, y1 - bl.1), bl, FRAC_PI_2),
    ];
    let mut points = Vec::new();
    for ((cx, cy), (rx, ry), start) in arcs {
        if rx <= 0.0 || ry <= 0.0 {
            points.push((cx, cy));
            continue;
        }
        let steps = (rx.max(ry).sqrt() * 4.0).ceil().clamp(4.0, 48.0) as usize;
        for step in 0..=steps {
            let angle = start + FRAC_PI_2 * step as f32 / steps as f32;
            points.push((cx + rx * angle.cos(), cy + ry * angle.sin()));
        }
    }
    points
}

/// The half planes `a·x + b·y + c >= 0` bounding one side's part of the box:
/// the two lines from the side's outer corners through its inner corners, and
/// the box's center line parallel to the side.
fn wedge(side: Side, w: f32, h: f32, widths: Widths) -> [(f32, f32, f32); 3] {
    // The line through `corner` along `direction`, as `cross(direction, p - corner)`.
    let line = |corner: (f32, f32), (dx, dy): (f32, f32)| (-dy, dx, dy * corner.0 - dx * corner.1);
    let flip = |(a, b, c): (f32, f32, f32)| (-a, -b, -c);
    let Widths {
        left,
        top,
        right,
        bottom,
    } = widths;
    let tl = line((0.0, 0.0), diagonal(left, top, 1.0, 1.0));
    let tr = line((w, 0.0), diagonal(right, top, -1.0, 1.0));
    let br = line((w, h), diagonal(right, bottom, -1.0, -1.0));
    let bl = line((0.0, h), diagonal(left, bottom, 1.0, -1.0));
    match side {
        Side::Top => [flip(tl), tr, (0.0, -1.0, h / 2.0)],
        Side::Right => [flip(tr), br, (1.0, 0.0, -w / 2.0)],
        Side::Bottom => [flip(br), bl, (0.0, 1.0, -h / 2.0)],
        Side::Left => [flip(bl), tl, (-1.0, 0.0, w / 2.0)],
    }
}

/// The direction from an outer corner to the inner corner, `sx`/`sy` pointing
/// into the box. Two zero widths meet along the box's diagonal.
fn diagonal(horizontal: f32, vertical: f32, sx: f32, sy: f32) -> (f32, f32) {
    if horizontal <= 0.0 && vertical <= 0.0 {
        (sx, sy)
    } else {
        (horizontal * sx, vertical * sy)
    }
}

/// `polygon` cut by each half plane in turn.
fn clip(polygon: &[(f32, f32)], planes: &[(f32, f32, f32)]) -> Vec<(f32, f32)> {
    let mut points = polygon.to_vec();
    for (a, b, c) in planes {
        let side = |(x, y): (f32, f32)| a * x + b * y + c;
        let mut next = Vec::with_capacity(points.len() + 2);
        for (i, current) in points.iter().enumerate() {
            let previous = points[(i + points.len() - 1) % points.len()];
            let (sc, sp) = (side(*current), side(previous));
            if (sc >= 0.0) != (sp >= 0.0) {
                let t = sp / (sp - sc);
                next.push((
                    previous.0 + (current.0 - previous.0) * t,
                    previous.1 + (current.1 - previous.1) * t,
                ));
            }
            if sc >= 0.0 {
                next.push(*current);
            }
        }
        points = next;
        if points.is_empty() {
            break;
        }
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: u32 = 0xffff0000;

    fn area(polygon: &[(f32, f32)]) -> f32 {
        let n = polygon.len();
        (0..n)
            .map(|i| {
                let (a, b) = (polygon[i], polygon[(i + 1) % n]);
                a.0 * b.1 - b.0 * a.1
            })
            .sum::<f32>()
            .abs()
            / 2.0
    }

    fn uniform(width: f32) -> Widths {
        Widths {
            left: width,
            top: width,
            right: width,
            bottom: width,
        }
    }

    fn round(radius: f32) -> Radii {
        Radii {
            tl: radius,
            tr: radius,
            br: radius,
            bl: radius,
        }
    }

    #[test]
    fn a_circle_s_top_side_is_the_quarter_of_the_ring_between_the_diagonals() {
        let sides = side_outlines((14.0, 14.0), uniform(1.5), round(9999.0), [0, RED, 0, 0]);
        assert_eq!(sides.len(), 1);
        let (side, outer, inner) = &sides[0];
        assert_eq!(*side, Side::Top);
        for (x, y) in outer.iter().chain(inner) {
            let radius = ((x - 7.0).powi(2) + (y - 7.0).powi(2)).sqrt();
            assert!(radius <= 7.0 + 1e-3, "({x}, {y}) is outside the circle");
            assert!(*y <= 7.0 + 1e-3, "({x}, {y}) is below the center");
            assert!(
                (y - 7.0).abs() + 1e-3 >= (x - 7.0).abs(),
                "({x}, {y}) is outside the top wedge"
            );
        }
        let quarter_ring = std::f32::consts::PI * (7.0f32.powi(2) - 5.5f32.powi(2)) / 4.0;
        let ring = area(outer) - area(inner);
        assert!(
            (ring - quarter_ring).abs() < quarter_ring * 0.03,
            "{ring} vs {quarter_ring}"
        );
    }

    #[test]
    fn the_four_sides_of_a_rounded_box_cover_its_ring_once() {
        let widths = Widths {
            left: 2.0,
            top: 6.0,
            right: 3.0,
            bottom: 1.0,
        };
        let radii = Radii {
            tl: 12.0,
            tr: 4.0,
            br: 20.0,
            bl: 0.0,
        };
        let sides = side_outlines((100.0, 40.0), widths, radii, [RED, 2, 3, 4]);
        assert_eq!(sides.len(), 4);
        let painted: f32 = sides.iter().map(|(_, o, i)| area(o) - area(i)).sum();
        let clamped = clamp_radii(100.0, 40.0, radii);
        let outer = rounded_rect(0.0, 0.0, 100.0, 40.0, outer_corners(clamped));
        let inner = rounded_rect(2.0, 6.0, 97.0, 39.0, inner_corners(clamped, widths));
        let ring = area(&outer) - area(&inner);
        assert!((painted - ring).abs() < 0.05, "{painted} vs {ring}");
    }

    #[test]
    fn a_border_whose_visible_sides_share_a_color_is_left_to_the_quad() {
        let widths = Widths {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 4.0,
        };
        assert!(!paints_sides([0, 0, 0, RED], widths, round(12.0), true));
        assert!(!paints_sides([RED; 4], uniform(2.0), round(12.0), true));
        assert!(!paints_sides(
            [0, RED, 0, 0],
            uniform(2.0),
            round(0.0),
            true
        ));
        assert!(!paints_sides(
            [0, RED, 0, 0],
            uniform(2.0),
            round(4.0),
            false
        ));
        assert!(paints_sides([0, RED, 0, 0], uniform(2.0), round(4.0), true));
    }
}
