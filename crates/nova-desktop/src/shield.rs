//! The shield beside an index that this device helps preserve. It fills up as data arrives.
use std::collections::BTreeMap;

/// How far this device is with an index, and whether it is working on that now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shield {
    pub percent: u8,
    pub working: bool,
}

/// By index ID.
pub type Shields = BTreeMap<String, Shield>;
pub type Point = (f64, f64);

/// The width and height that the shape is drawn in, and how thick its line is.
pub const SIZE: f64 = 16.;
pub const LINE: f64 = 1.15;
/// Between two steps of a moving picture, in milliseconds.
pub const FRAME: u32 = 66;
const TOP: f64 = 1.3;
const TIP: f64 = 14.8;

/// How high the shield is filled. A started one is never quite empty, and an unfinished one never looks full.
fn level(percent: u8) -> f64 {
    if percent >= 100 {
        1.
    } else {
        0.16 + 0.66 * f64::from(percent) / 100.
    }
}

/// The closed line around the shield.
pub fn outline() -> Vec<Point> {
    let curve = |[a, b, c, d]: [Point; 4]| {
        (0..10).map(move |i| {
            let t = f64::from(i) / 10.;
            let (w, x, y, z) = ((1. - t).powi(3), 3. * (1. - t).powi(2) * t, 3. * (1. - t) * t * t, t.powi(3));
            (w * a.0 + x * b.0 + y * c.0 + z * d.0, w * a.1 + x * b.1 + y * c.1 + z * d.1)
        })
    };
    let mut points: Vec<Point> = curve([(8., TOP), (9.6, 2.7), (11.6, 3.4), (13.6, 3.4)]).collect();
    points.push((13.6, 3.4));
    points.extend(curve([(13.6, 7.6), (13.6, 11.2), (11.2, 13.6), (8., TIP)]));
    let left: Vec<Point> = points[1..].iter().rev().map(|(x, y)| (SIZE - x, *y)).collect();
    points.push((8., TIP));
    points.extend(left);
    points
}

/// One frame of a shield.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Picture {
    level: f64,
    /// How far the waves have moved, in wavelengths. Without it the surface is flat.
    phase: Option<f64>,
}

impl Picture {
    fn surface(self, x: f64) -> f64 {
        let wave = self.phase.map_or(0., |phase| 0.85 * (std::f64::consts::TAU * (x / 11. + phase)).sin());
        TIP - (TIP - TOP) * self.level + wave
    }

    /// What is filled. It reaches past the outline, which has to clip it.
    #[cfg(not(windows))]
    pub fn filling(self) -> Vec<Point> {
        if self.level >= 1. {
            return vec![(0., 0.), (SIZE, 0.), (SIZE, SIZE), (0., SIZE)];
        }
        let steps = (0..=32).map(|i| f64::from(i) * SIZE / 32.);
        steps.map(|x| (x, self.surface(x))).chain([(SIZE, SIZE), (0., SIZE)]).collect()
    }

    /// How much of each pixel the shield covers, for systems that cannot draw smooth shapes.
    #[cfg(any(windows, test))]
    pub fn mask(self, size: usize) -> Vec<u8> {
        const GRID: usize = 4;
        let outline = outline();
        let edges: Vec<_> = outline.iter().zip(outline.iter().cycle().skip(1)).map(|(a, b)| (*a, *b)).collect();
        let covered = |(x, y): Point| {
            let near = edges.iter().any(|&((ax, ay), (bx, by))| {
                let (dx, dy) = (bx - ax, by - ay);
                let length = (dx * dx + dy * dy).max(1e-9);
                let t = (((x - ax) * dx + (y - ay) * dy) / length).clamp(0., 1.);
                (x - ax - t * dx).hypot(y - ay - t * dy) <= LINE / 2.
            });
            let crossed = edges
                .iter()
                .filter(|((ax, ay), (bx, by))| (ay > &y) != (by > &y) && x < (bx - ax) * (y - ay) / (by - ay) + ax);
            near || (crossed.count() % 2 == 1 && (self.level >= 1. || y >= self.surface(x)))
        };
        let unit = SIZE / (size * GRID) as f64;
        let mut mask = vec![0; size * size];
        for (i, pixel) in mask.iter_mut().enumerate() {
            let (left, top) = (i % size * GRID, i / size * GRID);
            let spots = (0..GRID * GRID).map(|n| ((left + n % GRID) as f64 + 0.5, (top + n / GRID) as f64 + 0.5));
            let hits = spots.filter(|(x, y)| covered((x * unit, y * unit))).count();
            *pixel = (hits * 255 / (GRID * GRID)) as u8;
        }
        mask
    }
}

/// The shields of the sidebar, and how they move.
#[derive(Default)]
pub struct Motion {
    shields: Shields,
    levels: BTreeMap<String, f64>,
    phase: f64,
    still: bool,
}

impl Motion {
    /// Show other values. `still` is for users who turned animations off.
    pub fn set(&mut self, shields: &Shields, still: bool) {
        self.levels.retain(|id, _| shields.contains_key(id));
        for (id, shield) in shields {
            let now = self.levels.entry(id.clone()).or_insert_with(|| level(shield.percent));
            if still {
                *now = level(shield.percent);
            }
        }
        (self.shields, self.still) = (shields.clone(), still);
    }

    pub fn get(&self, id: &str) -> Option<Picture> {
        let (shield, level) = (self.shields.get(id)?, *self.levels.get(id)?);
        Some(Picture { level, phase: (shield.working && !self.still).then_some(self.phase) })
    }

    fn moves(&self, id: &str, shield: &Shield) -> bool {
        !self.still && (shield.working || self.levels.get(id) != Some(&level(shield.percent)))
    }

    pub fn is_moving(&self) -> bool {
        self.shields.iter().any(|(id, shield)| self.moves(id, shield))
    }

    /// Go on to the next frame, and say which shields it changed.
    pub fn step(&mut self) -> Vec<String> {
        let moving: Vec<_> =
            self.shields.iter().filter(|(id, s)| self.moves(id, s)).map(|(id, s)| (id.clone(), *s)).collect();
        self.phase = (self.phase + f64::from(FRAME) / 1800.).fract();
        for (id, shield) in &moving {
            let (now, goal) = (self.levels.get_mut(id).unwrap(), level(shield.percent));
            *now += (goal - *now) * 0.2;
            if (goal - *now).abs() < 0.01 {
                *now = goal;
            }
        }
        moving.into_iter().map(|(id, _)| id).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ink(picture: Picture, size: usize) -> u32 {
        picture.mask(size).iter().map(|n| u32::from(*n)).sum()
    }

    #[test]
    fn a_shield_fills_from_the_bottom_and_shows_when_it_is_done() {
        let still = |percent| Picture { level: level(percent), phase: None };
        for size in [16, 20, 24, 32] {
            let filled: Vec<_> = (0..=100).map(|n| ink(still(n), size)).collect();
            assert!(filled.is_sorted(), "{filled:?}");
            let line = ink(Picture { level: 0., phase: None }, size);
            assert!(filled[0] > line * 102 / 100, "a start can be seen");
            assert!(filled[99] < filled[100] * 97 / 100, "99% is not taken for the end");
            for phase in [0., 0.3, 0.6, 0.9] {
                let moving = ink(Picture { level: level(50), phase: Some(phase) }, size);
                assert!(filled[25] < moving && moving < filled[75]);
            }
        }
        // It is the same on both sides, and leaves the corners free.
        let mask = still(40).mask(16);
        assert!((0..256).all(|i| mask[i].abs_diff(mask[i / 16 * 16 + 15 - i % 16]) <= 16));
        assert_eq!([mask[0], mask[15], mask[240], mask[255]], [0; 4]);
        assert_eq!(still(100).mask(16)[8 * 16 + 8], 255);
    }

    #[test]
    fn shields_move_only_while_there_is_work() {
        let shields = |percent, working| Shields::from([("a".to_owned(), Shield { percent, working })]);
        let mut motion = Motion::default();
        motion.set(&shields(40, false), false);
        assert!(!motion.is_moving() && motion.step().is_empty());
        motion.set(&shields(40, true), false);
        let before = motion.get("a");
        assert_eq!(motion.step(), ["a"]);
        assert_ne!(motion.get("a"), before);
        // The last part fills up before it stops.
        motion.set(&shields(100, false), false);
        let steps = std::iter::from_fn(|| motion.is_moving().then(|| motion.step())).take(100).count();
        assert!((5..40).contains(&steps), "{steps}");
        assert_eq!(motion.get("a"), Some(Picture { level: 1., phase: None }));
        // Without animations, values change at once.
        motion.set(&shields(10, true), true);
        assert!(!motion.is_moving());
        assert_eq!(motion.get("a"), Some(Picture { level: level(10), phase: None }));
        motion.set(&Shields::new(), false);
        assert_eq!(motion.get("a"), None);
    }
}
