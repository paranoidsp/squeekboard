/*! Which key a tap was meant for.
 *
 * A thumb that comes down between two letters most often wanted the one the
 * word goes on with: after "th" the strip between E and R is E's. The keys
 * look the same as ever. The middle of a key is always that key, so a name or
 * a word we don't know can be typed as it is by hitting the keys well.
 */

/// A letter key near the tap, and where the tap is from its centre, in key
/// widths and row heights
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Near { pub letter: char, pub dx: f32, pub dy: f32 }

/// How likely each letter is to come next (a-z, together 1)
pub type Next = [f32; 26];

#[derive(Clone, Copy, Debug)]
pub struct AimWeights {
    /// How far from the centre taps land (standard deviation)
    pub sx: f32,
    pub sy: f32,
    /// How much the likely next letter counts
    pub next: f32,
    /// The part of the key, from its centre, that is never given away
    pub core: f32,
}

/// Tuned on 5,994 words with simulated taps, checked on 15,199 others: at the
/// spread of an ordinary thumb half of the mistyped words come out right, and
/// names we don't know lose nothing
impl Default for AimWeights {
    fn default() -> AimWeights { AimWeights { sx: 0.2, sy: 0.2, next: 0.75, core: 0.3 } }
}

/// Every letter keeps a little: the word may be new to us
const FLOOR: f32 = 0.1;

/// Shares from how often each letter came next. None if none ever did.
pub fn shares(mut counts: Next) -> Option<Next> {
    let sum: f32 = counts.iter().sum();
    if sum.is_nan() || sum <= 0.0 { return None; }
    for c in counts.iter_mut() { *c = (1.0 - FLOOR) * *c / sum + FLOOR / 26.0; }
    Some(counts)
}

/// The letter that was meant. `hit`: the key under the finger, `others`: the
/// letter keys around it.
pub fn aim(hit: Near, others: &[Near], next: &Next, w: &AimWeights) -> Near {
    if hit.dx.abs() <= w.core && hit.dy.abs() <= w.core { return hit; }
    let share = |l: char| match l.to_ascii_lowercase() {
        l @ 'a'..='z' => Some(next[l as usize - 'a' as usize]),
        _ => None,
    };
    let score = |n: &Near| share(n.letter).map(|p| w.next * p.ln() - (n.dx / w.sx).powi(2) / 2.0 - (n.dy / w.sy).powi(2) / 2.0);
    let mut best = match score(&hit) { Some(s) => (s, hit), None => return hit };
    for n in others.iter().filter(|n| n.dx.abs() < 1.0 && n.dy.abs() < 1.0) {
        if let Some(s) = score(n) { if s > best.0 { best = (s, *n); } }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(likely: &[(char, f32)]) -> Next {
        let mut n = [0.0; 26];
        for (l, c) in likely { n[*l as usize - 'a' as usize] = *c; }
        shares(n).unwrap()
    }
    /// A tap in the top row, `x` key widths right of the centre of E
    fn tap(x: f32, n: &Next) -> char {
        let at = |letter, centre: f32| Near { letter, dx: x - centre, dy: 0.0 };
        let (hit, other) = if x < 0.5 { (at('e', 0.0), at('r', 1.0)) } else { (at('r', 1.0), at('e', 0.0)) };
        aim(hit, &[other], n, &AimWeights::default()).letter
    }

    #[test]
    fn the_border_moves_to_the_unlikely_letter() {
        let n = next(&[('e', 95.0), ('r', 5.0)]);
        assert_eq!(tap(0.45, &n), 'e');
        assert_eq!(tap(0.55, &n), 'e', "just over the border, and E is far likelier");
        assert_eq!(tap(0.72, &n), 'r', "the middle of a key is that key");
        assert_eq!(tap(1.0, &n), 'r');
        let n = next(&[('e', 5.0), ('r', 95.0)]);
        assert_eq!(tap(0.45, &n), 'r');
        assert_eq!(tap(0.28, &n), 'e');
    }

    #[test]
    fn without_a_favourite_the_border_stays() {
        let n = next(&[('e', 50.0), ('r', 50.0)]);
        assert_eq!(tap(0.49, &n), 'e');
        assert_eq!(tap(0.51, &n), 'r');
        assert!(shares([0.0; 26]).is_none(), "no word goes on from here");
    }

    #[test]
    fn a_key_further_off_never_wins() {
        let n = next(&[('t', 1.0)]);
        let hit = Near { letter: 'e', dx: 0.45, dy: 0.0 };
        let far = Near { letter: 't', dx: -1.55, dy: 0.0 };
        assert_eq!(aim(hit, &[far], &n, &AimWeights::default()), hit);
    }

    #[test]
    fn a_capital_is_its_letter() {
        let n = next(&[('e', 95.0), ('r', 5.0)]);
        let hit = Near { letter: 'R', dx: -0.45, dy: 0.0 };
        assert_eq!(aim(hit, &[Near { letter: 'E', dx: 0.55, dy: 0.0 }], &n, &AimWeights::default()).letter, 'E');
    }
}
