//! Arithmetic in the field of 65,536 elements that CTDB's parity is in, and
//! the Reed-Solomon decoding built on it.
//!
//! Every column of parity is decoded alone. The unknown errors and the known
//! gaps (erasures) in it share its 16 checks: an error costs two, since its
//! place must be found as well as its value, and a gap costs one.

/// x¹⁶ + x¹² + x³ + x + 1, whose root 2 generates every element but 0.
const POLYNOMIAL: u32 = 0x1100B;
const ORDER: usize = 65_535;

/// Logarithms and powers of 2 in the field.
#[derive(Debug)]
pub struct Field {
    log: Vec<u16>,
    /// Twice over, so that a sum of two logarithms needs no remainder.
    power: Vec<u16>,
}

impl Default for Field {
    fn default() -> Self {
        let mut log = vec![0_u16; ORDER + 1];
        let mut power = Vec::with_capacity(ORDER * 2);
        let mut value = 1_u32;
        for exponent in 0..ORDER {
            power.push(value as u16);
            if let Some(slot) = log.get_mut(value as usize) {
                *slot = exponent as u16;
            }
            value <<= 1;
            if value > ORDER as u32 {
                value ^= POLYNOMIAL;
            }
        }
        power.extend_from_within(..);
        Self { log, power }
    }
}

impl Field {
    fn log(&self, a: u16) -> usize {
        self.log.get(usize::from(a)).copied().map_or(0, usize::from)
    }

    /// 2 to a power.
    pub fn power(&self, exponent: usize) -> u16 {
        self.power.get(exponent % ORDER).copied().unwrap_or(0)
    }

    pub fn mul(&self, a: u16, b: u16) -> u16 {
        if a == 0 || b == 0 {
            return 0;
        }
        self.power(self.log(a) + self.log(b))
    }

    /// `b` is not 0.
    fn div(&self, a: u16, b: u16) -> u16 {
        if a == 0 {
            return 0;
        }
        self.power(self.log(a) + ORDER - self.log(b))
    }

    /// The products of one element with every other, as two tables of 256 for
    /// the other's low and high bytes.
    pub fn times(&self, a: u16) -> Times {
        let table = |shift: u32| std::array::from_fn(|byte| self.mul(a, (byte as u16) << shift));
        Times {
            low: table(0),
            high: table(8),
        }
    }

    /// The value at `x` of a polynomial, its lowest coefficient first.
    fn at(&self, polynomial: &[u16], x: u16) -> u16 {
        polynomial
            .iter()
            .rev()
            .fold(0, |sum, coefficient| self.mul(sum, x) ^ coefficient)
    }

    /// The product of two polynomials, cut to `terms` terms.
    fn product(&self, a: &[u16], b: &[u16], terms: usize) -> Vec<u16> {
        let mut product = vec![0; terms];
        for (i, a) in a.iter().enumerate() {
            for (slot, b) in product.iter_mut().skip(i).zip(b) {
                *slot ^= self.mul(*a, *b);
            }
        }
        product
    }

    /// Finds what is wrong in one column of `length` words, from how its
    /// checks differ from the right ones. `gaps` are places that are known to
    /// be suspect, whether or not they turn out wrong. A place is an exponent:
    /// how many words come after it.
    ///
    /// Gives each wrong place with what to XOR into it, or `None` if there is
    /// more wrong than the checks can tell. At the very limit of the checks a
    /// column beyond repair can be taken for one that is not, so the caller
    /// must hold the result to a checksum.
    pub fn correct(
        &self,
        checks: &[u16],
        gaps: &[usize],
        length: usize,
    ) -> Option<Vec<(usize, u16)>> {
        if checks.iter().all(|check| *check == 0) {
            return Some(Vec::new());
        }
        let count = checks.len();
        if gaps.len() > count {
            return None;
        }
        // The locator: a polynomial with a root at the inverse of each wrong
        // place. It starts with the gaps, and Berlekamp and Massey's method
        // adds the errors.
        let mut locator = vec![1_u16];
        for gap in gaps {
            let factor = [1, self.power(*gap)];
            locator = self.product(&locator, &factor, locator.len() + 1);
        }
        let mut previous = locator.clone();
        let mut degree = gaps.len();
        let mut last = 1_u16;
        let mut behind = 1;
        for step in gaps.len()..count {
            let gap = locator
                .iter()
                .zip(checks.get(..=step)?.iter().rev())
                .fold(0, |sum, (a, b)| sum ^ self.mul(*a, *b));
            if gap == 0 {
                behind += 1;
                continue;
            }
            let scale = self.div(gap, last);
            let mut next = locator.clone();
            next.resize(next.len().max(previous.len() + behind), 0);
            for (slot, term) in next.iter_mut().skip(behind).zip(&previous) {
                *slot ^= self.mul(scale, *term);
            }
            if 2 * degree <= step + gaps.len() {
                degree = step + 1 + gaps.len() - degree;
                previous = locator;
                last = gap;
                behind = 1;
            } else {
                behind += 1;
            }
            locator = next;
        }
        while locator.last() == Some(&0) {
            locator.pop();
        }
        // An error costs two checks and a gap one.
        if locator.len() != degree + 1 || 2 * degree > count + gaps.len() {
            return None;
        }

        let places: Vec<usize> = (0..length)
            .filter(|place| self.at(&locator, self.power(ORDER - place % ORDER)) == 0)
            .collect();
        if places.len() != degree {
            return None;
        }
        // Forney's method: each value from the locator's derivative, in which
        // only the odd terms are left.
        let evaluator = self.product(checks, &locator, count);
        let slope: Vec<u16> = locator
            .iter()
            .enumerate()
            .skip(1)
            .map(|(at, term)| if at % 2 == 1 { *term } else { 0 })
            .collect();
        places
            .into_iter()
            .map(|place| {
                let inverse = self.power(ORDER - place % ORDER);
                let slope = self.at(&slope, inverse);
                (slope != 0).then(|| {
                    let value = self.div(self.at(&evaluator, inverse), slope);
                    (place, self.mul(value, self.power(place)))
                })
            })
            .filter(|found| found.is_none_or(|(_, value)| value != 0))
            .collect()
    }
}

/// One element's products, for multiplying a great many words by it.
#[derive(Debug)]
pub struct Times {
    low: [u16; 256],
    high: [u16; 256],
}

impl Times {
    #[inline]
    #[allow(clippy::indexing_slicing)] // A byte is always within 256.
    pub fn of(&self, b: u16) -> u16 {
        let [low, high] = b.to_le_bytes();
        self.low[usize::from(low)] ^ self.high[usize::from(high)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LENGTH: usize = 3000;

    fn checks(field: &Field, wrong: &[(usize, u16)]) -> Vec<u16> {
        (0..16)
            .map(|check| {
                wrong.iter().fold(0, |sum, (place, value)| {
                    sum ^ field.mul(*value, field.power(check * place))
                })
            })
            .collect()
    }

    fn wrong(count: usize) -> Vec<(usize, u16)> {
        (0..count)
            .map(|n| (n * 331 + 7, (n * 7919 + 1) as u16))
            .collect()
    }

    fn sorted(mut found: Vec<(usize, u16)>) -> Vec<(usize, u16)> {
        found.sort_unstable();
        found
    }

    #[test]
    fn two_generates_the_whole_field() {
        let field = Field::default();
        assert_eq!(field.mul(field.power(ORDER - 1), 2), 1);
        assert_eq!(field.times(0xBEEF).of(0x1234), field.mul(0xBEEF, 0x1234));
    }

    #[test]
    fn up_to_eight_errors_are_found_with_no_help() {
        let field = Field::default();
        for count in 0..=8 {
            let wrong = wrong(count);
            let found = field.correct(&checks(&field, &wrong), &[], LENGTH);
            assert_eq!(found.map(sorted), Some(wrong), "{count} errors");
        }
        assert_eq!(field.correct(&checks(&field, &wrong(9)), &[], LENGTH), None);
    }

    #[test]
    fn known_places_double_what_can_be_corrected() {
        let field = Field::default();
        let wrong = wrong(9);
        let checks_of_nine = checks(&field, &wrong);
        // Four gaps and five errors need 14 checks.
        let gaps: Vec<usize> = wrong.iter().take(4).map(|(place, _)| *place).collect();
        let found = field.correct(&checks_of_nine, &gaps, LENGTH);
        assert_eq!(found.map(sorted), Some(wrong));

        let most = (0..16)
            .map(|n| (n * 150, 0x4000 | n as u16))
            .collect::<Vec<_>>();
        let gaps: Vec<usize> = most.iter().map(|(place, _)| *place).collect();
        let found = field.correct(&checks(&field, &most), &gaps, LENGTH);
        assert_eq!(found.map(sorted), Some(most));
    }

    #[test]
    fn suspect_place_that_was_right_is_left_alone() {
        let field = Field::default();
        let wrong = wrong(3);
        let gaps = [wrong[0].0, 500, 600, 700];
        let found = field.correct(&checks(&field, &wrong), &gaps, LENGTH);
        assert_eq!(found.map(sorted), Some(wrong));
    }
}
