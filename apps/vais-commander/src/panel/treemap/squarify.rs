//! The squarified treemap layout (Bruls, Huizing, van Wijk): sizes become
//! rectangles of proportional area that stay as close to squares as the
//! order allows, so small and large items both stay readable.

/// A rectangle in pixels, relative to the treemap's origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    /// Smaller by `left`, `top`, `right`, `bottom`; empty rather than negative.
    pub fn inset(&self, left: f32, top: f32, right: f32, bottom: f32) -> Rect {
        Rect {
            x: self.x + left,
            y: self.y + top,
            w: (self.w - left - right).max(0.0),
            h: (self.h - top - bottom).max(0.0),
        }
    }
}

/// Rectangles for `sizes` (largest first) filling `rect`, in the same order.
pub fn squarify(sizes: &[f64], rect: Rect) -> Vec<Rect> {
    let total: f64 = sizes.iter().sum();
    let mut out = Vec::with_capacity(sizes.len());
    if total <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
        out.resize(
            sizes.len(),
            Rect {
                w: 0.0,
                h: 0.0,
                ..rect
            },
        );
        return out;
    }
    let scale = (rect.w as f64 * rect.h as f64) / total;
    let areas: Vec<f64> = sizes.iter().map(|s| s * scale).collect();
    let mut free = rect;
    let mut start = 0;
    while start < areas.len() {
        let side = free.w.min(free.h) as f64;
        // Grow the row while that makes its worst aspect ratio better.
        let mut end = start + 1;
        let mut sum = areas[start];
        let mut worst = worst_ratio(&areas[start..end], sum, side);
        while end < areas.len() {
            let next_sum = sum + areas[end];
            let next_worst = worst_ratio(&areas[start..=end], next_sum, side);
            if next_worst > worst {
                break;
            }
            sum = next_sum;
            worst = next_worst;
            end += 1;
        }
        // The last row takes what is left, so rounding leaves no gap.
        let last = end == areas.len();
        if free.w >= free.h {
            // A column along the left edge.
            let width = if last {
                free.w
            } else {
                (sum / free.h as f64) as f32
            };
            let mut y = free.y;
            for (i, area) in areas[start..end].iter().enumerate() {
                let h = if i + 1 == end - start {
                    free.y + free.h - y
                } else {
                    (area / width as f64) as f32
                };
                out.push(Rect {
                    x: free.x,
                    y,
                    w: width,
                    h,
                });
                y += h;
            }
            free.x += width;
            free.w = (free.w - width).max(0.0);
        } else {
            // A row along the top edge.
            let height = if last {
                free.h
            } else {
                (sum / free.w as f64) as f32
            };
            let mut x = free.x;
            for (i, area) in areas[start..end].iter().enumerate() {
                let w = if i + 1 == end - start {
                    free.x + free.w - x
                } else {
                    (area / height as f64) as f32
                };
                out.push(Rect {
                    x,
                    y: free.y,
                    w,
                    h: height,
                });
                x += w;
            }
            free.y += height;
            free.h = (free.h - height).max(0.0);
        }
        start = end;
    }
    out
}

/// The worst aspect ratio of a row of `areas` (summing to `sum`) laid
/// along a side of length `side`.
fn worst_ratio(areas: &[f64], sum: f64, side: f64) -> f64 {
    let (mut max, mut min) = (f64::MIN, f64::MAX);
    for &a in areas {
        max = max.max(a);
        min = min.min(a);
    }
    if min <= 0.0 || sum <= 0.0 {
        return f64::MAX;
    }
    let (side2, sum2) = (side * side, sum * sum);
    (side2 * max / sum2).max(sum2 / (side2 * min))
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: Rect = Rect {
        x: 10.0,
        y: 20.0,
        w: 600.0,
        h: 400.0,
    };

    #[test]
    fn areas_follow_the_sizes_and_fill_the_rectangle() {
        let sizes = [6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0];
        let rects = squarify(&sizes, R);
        assert_eq!(rects.len(), sizes.len());
        let total: f64 = sizes.iter().sum();
        let area = (R.w * R.h) as f64;
        for (size, r) in sizes.iter().zip(&rects) {
            let expected = size / total * area;
            assert!(((r.w * r.h) as f64 - expected).abs() < expected * 0.01);
            assert!(r.x >= R.x - 0.01 && r.y >= R.y - 0.01);
            assert!(r.x + r.w <= R.x + R.w + 0.01 && r.y + r.h <= R.y + R.h + 0.01);
        }
        let covered: f32 = rects.iter().map(|r| r.w * r.h).sum();
        assert!((covered - R.w * R.h).abs() < 1.0);
    }

    #[test]
    fn equal_sizes_make_squares() {
        let rects = squarify(
            &[1.0; 4],
            Rect {
                w: 400.0,
                h: 400.0,
                ..R
            },
        );
        for r in rects {
            assert!((r.w - 200.0).abs() < 0.01 && (r.h - 200.0).abs() < 0.01);
        }
    }

    #[test]
    fn nothing_to_lay_out() {
        assert!(squarify(&[], R).is_empty());
        let empty = squarify(&[0.0, 0.0], R);
        assert!(empty.iter().all(|r| r.w * r.h == 0.0));
    }
}
