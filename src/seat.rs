const ORDINAL_TO_VERTEX: [u8; 6] = [0, 3, 5, 2, 4, 1];

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Right60,
    Right30,
    Ahead,
    Left30,
    Left60,
}

#[allow(dead_code)]
impl Direction {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Direction::Right60 => "R60°",
            Direction::Right30 => "R30°",
            Direction::Ahead => "0°",
            Direction::Left30 => "L30°",
            Direction::Left60 => "L60°",
        }
    }
}

#[allow(dead_code)]
pub(crate) fn relative_azimuth(listener: u8, source: u8) -> Direction {
    assert!(listener < 6 && source < 6, "seats are 0-5");
    assert_ne!(listener, source, "a seat never hears itself");
    let listener = ORDINAL_TO_VERTEX[listener as usize];
    let source = ORDINAL_TO_VERTEX[source as usize];
    match (source + 6 - listener) % 6 {
        1 => Direction::Right60,
        2 => Direction::Right30,
        3 => Direction::Ahead,
        4 => Direction::Left30,
        5 => Direction::Left60,
        _ => unreachable!("distinct seats occupy distinct vertices"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::brir::Brirs;
    use std::collections::HashSet;

    fn mirror(direction: Direction) -> Direction {
        match direction {
            Direction::Right60 => Direction::Left60,
            Direction::Right30 => Direction::Left30,
            Direction::Ahead => Direction::Ahead,
            Direction::Left30 => Direction::Right30,
            Direction::Left60 => Direction::Right60,
        }
    }

    #[test]
    fn seat_zero_hears_the_agreed_directions() {
        let expected = [
            (1, "0°"),
            (2, "L60°"),
            (3, "R30°"),
            (4, "L30°"),
            (5, "R60°"),
        ];
        for (source, label) in expected {
            assert_eq!(
                relative_azimuth(0, source).label(),
                label,
                "seat 0 -> {source}"
            );
        }
    }

    #[test]
    fn reciprocity_mirrors_left_and_right_over_all_pairs() {
        for a in 0..6 {
            for b in 0..6 {
                if a == b {
                    continue;
                }
                assert_eq!(
                    relative_azimuth(a, b),
                    mirror(relative_azimuth(b, a)),
                    "azimuth({a},{b}) must mirror azimuth({b},{a})"
                );
            }
        }
    }

    #[test]
    fn every_pair_lands_on_one_of_the_five_measured_irs() {
        let brirs = Brirs::prepare(48_000).unwrap();
        let mut seen = HashSet::new();
        for a in 0..6 {
            for b in 0..6 {
                if a == b {
                    continue;
                }
                let direction = relative_azimuth(a, b);
                assert_eq!(
                    brirs.seat_for(direction).label(),
                    direction.label(),
                    "the BRIR for azimuth({a},{b}) must carry its label"
                );
                seen.insert(direction.label());
            }
        }
        assert_eq!(seen.len(), 5, "all five measured directions must occur");
    }

    #[test]
    #[should_panic(expected = "a seat never hears itself")]
    fn a_seat_never_hears_itself() {
        relative_azimuth(2, 2);
    }

    #[test]
    #[should_panic(expected = "seats are 0-5")]
    fn seats_beyond_the_hexagon_are_rejected() {
        relative_azimuth(6, 0);
    }
}
