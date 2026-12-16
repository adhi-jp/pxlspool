use super::Position;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Point {
    // Integer tenths of a millisecond, including for slope comparisons.
    pub t: u64,
    pub pos: Position,
}

#[derive(Default)]
pub(super) struct Motion {
    anchor: Option<Point>,
    candidate: Option<Point>,
    x: Window,
    y: Window,
}

#[derive(Default)]
struct Window {
    low: Option<Slope>,
    high: Option<Slope>,
}

#[derive(Clone, Copy)]
struct Slope(i64, u64);

impl Slope {
    fn below(self, other: Self) -> bool {
        i128::from(self.0) * i128::from(other.1) < i128::from(other.0) * i128::from(self.1)
    }
}

impl Window {
    fn accept(&mut self, slope: Slope) -> bool {
        // The endpoint itself must satisfy every earlier sample, even when
        // the new tolerance interval overlaps the existing one.
        if self.low.is_some_and(|low| slope.below(low))
            || self.high.is_some_and(|high| high.below(slope))
        {
            return false;
        }
        let low = Slope(slope.0 - 1, slope.1);
        let high = Slope(slope.0 + 1, slope.1);
        if self.low.is_none_or(|old| old.below(low)) {
            self.low = Some(low);
        }
        if self.high.is_none_or(|old| high.below(old)) {
            self.high = Some(high);
        }
        true
    }
}

impl Motion {
    fn accepts(&mut self, a: Point, b: Point) -> bool {
        let dt = b.t - a.t;
        self.x.accept(Slope(i64::from(b.pos.x) - i64::from(a.pos.x), dt))
            && self.y.accept(Slope(i64::from(b.pos.y) - i64::from(a.pos.y), dt))
    }

    fn reset(&mut self, anchor: Point) {
        *self = Self { anchor: Some(anchor), ..Self::default() };
    }

    // Return the move to write before this event, and its adjusted time.
    // Buttons and wheel steps supply their own endpoint.
    pub fn push(&mut self, mut p: Point, discrete: bool) -> (Option<Point>, u64) {
        let Some(anchor) = self.anchor else {
            self.reset(p);
            return ((!discrete).then_some(p), p.t);
        };
        let last = self.candidate.unwrap_or(anchor);
        if p.t <= last.t {
            if p.pos == last.pos {
                if !discrete {
                    return (None, last.t);
                }
                if self.candidate.is_some() {
                    self.reset(last);
                    return (None, last.t);
                }
            }
            p.t = last.t + 1;
        }
        let mut emit = None;
        if !self.accepts(anchor, p) {
            emit = self.flush();
            self.accepts(last, p);
        }
        if discrete {
            self.reset(p);
        } else {
            self.candidate = Some(p);
        }
        (emit, p.t)
    }

    pub fn flush(&mut self) -> Option<Point> {
        let p = self.candidate?;
        self.reset(p);
        Some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(samples: impl IntoIterator<Item = (u64, i32, i32, bool)>) -> Vec<Point> {
        let mut motion = Motion::default();
        let mut observed = Vec::<Point>::new();
        let mut written = Vec::new();
        for (t, x, y, discrete) in samples {
            let pos = Position { x, y };
            let (emit, adjusted) = motion.push(Point { t, pos }, discrete);
            written.extend(emit);
            if let Some(last) = observed.last() {
                if t <= last.t && last.pos != pos {
                    assert_eq!(adjusted, last.t + 1);
                } else if t > last.t {
                    assert_eq!(adjusted, t);
                }
            }
            let point = Point { t: adjusted, pos };
            observed.push(point);
            if discrete {
                written.push(point);
            }
        }
        written.extend(motion.flush());
        assert_eq!(observed.first(), written.first());
        assert_eq!(observed.last(), written.last());
        assert!(written.windows(2).all(|w| w[0].t < w[1].t));
        for p in observed {
            let i = written.partition_point(|w| w.t < p.t);
            let b = written[i];
            if b.t == p.t {
                assert_eq!(p, b);
                continue;
            }
            let a = written[i - 1];
            let u = (p.t - a.t) as f64 / (b.t - a.t) as f64;
            for (start, end, value) in [(a.pos.x, b.pos.x, p.pos.x), (a.pos.y, b.pos.y, p.pos.y)] {
                let estimate = f64::from(start) + u * (f64::from(end) - f64::from(start));
                assert!((estimate - f64::from(value)).abs() <= 1.0000001, "{a:?} {p:?} {b:?}");
            }
        }
        written
    }

    #[test]
    fn every_sample_interpolates_within_one_pixel_per_axis() {
        check([(0, 0, 0, false), (1, 0, 0, false), (2, 3, 0, false), (3, 0, 0, false)]);
        check([(0, 0, 0, false), (1, 0, 0, false), (1, 0, 3, true), (1, 0, 0, true)]);
        let (mut seed, mut t, mut x, mut y) = (17u32, 0, 0, 0);
        check((0..100_000).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            t += u64::from((seed >> 16) % 4);
            x += ((seed >> 8) % 7) as i32 - 3;
            y += ((seed >> 24) % 5) as i32 - 2;
            (t, x, y, seed % 17 == 0)
        }));
    }

    #[test]
    fn rests_and_constant_velocity_keep_only_the_endpoints() {
        for speed in [0, 3] {
            let points = check((0..10_000).map(|i| (i as u64, i * speed, -i * speed, false)));
            assert_eq!(points.len(), 2);
        }
    }
}
