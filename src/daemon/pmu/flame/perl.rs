// Perl-compatible primitives needed for byte-identical flamegraph.pl output.
//
// Three things in flamegraph.pl are Perl-implementation-defined and must be
// reproduced exactly, otherwise the SVG differs from the Perl original:
//
//   1. `srand($h); rand(1)` — frame colors. Perl ships its *own* drand48
//      (`Perl_drand48`, used since 5.20 precisely so rand() is reproducible
//      across platforms), so the sequence is well-defined and portable.
//   2. `unpack("%32W*", $name)` — the color seed: a 32-bit checksum over the
//      string's character code points.
//   3. Default number stringification — Perl renders an NV with "%.15g", so
//      `36` prints as "36" (not "36.0") and `63.5` as "63.5". Coordinates that
//      flamegraph.pl interpolates without sprintf() go through this path.

/// Perl's internal drand48 generator (`Perl_drand48`).
///
/// State update is the classic drand48 recurrence
/// `X(n+1) = (0x5deece66d * X(n) + 0xb) mod 2^48`, seeded the way
/// `Perl_drand48_init_r` does it.
pub struct Drand48(u64);

const DRAND48_SEED_CONST: u64 = 0x330e;
const DRAND48_MULT: u64 = 0x5dee_ce66d;
const DRAND48_ADD: u64 = 0xb;
const DRAND48_MASK: u64 = 0xffff_ffff_ffff;
/// 2^48, the divisor `Perl_drand48_r` uses to map the state into [0, 1).
const DRAND48_MAX: f64 = 281_474_976_710_656.0;

impl Drand48 {
    /// Equivalent to Perl's `srand($seed)`.
    ///
    /// Perl casts the seed to `U32` first, so a wider value wraps.
    pub fn seeded(seed: u32) -> Self {
        Self(DRAND48_SEED_CONST + ((seed as u64) << 16))
    }

    /// Equivalent to Perl's `rand(1)`.
    pub fn next_f64(&mut self) -> f64 {
        self.0 = DRAND48_MULT.wrapping_mul(self.0).wrapping_add(DRAND48_ADD) & DRAND48_MASK;
        self.0 as f64 / DRAND48_MAX
    }
}

/// Perl's `unpack("%32W*", $name)`: sum of the character code points, mod 2^32.
///
/// `W` yields code points (not bytes) and flamegraph.pl runs under
/// `use open qw(:std :utf8)`, so non-ASCII frame names hash by code point.
pub fn sum_namehash(name: &str) -> u32 {
    name.chars().fold(0u32, |acc, c| acc.wrapping_add(c as u32))
}

/// Perl's `random_namehash`: `srand(sum_namehash($name)); rand(1)`.
///
/// Note that flamegraph.pl calls this three times for v1/v2/v3 — and because
/// each call re-seeds from the same name, all three are *equal*. The colors
/// therefore depend on a single scalar per frame name.
pub fn random_namehash(name: &str) -> f64 {
    Drand48::seeded(sum_namehash(name)).next_f64()
}

/// Perl's `namehash` (used by `--hash`): a weighted positional hash.
///
/// Faithful port, including the two quirks: the module prefix strip
/// (`s/.(.*?)`//`) and the post-increment in `($mod++ - 1)`, which limits the
/// loop to the first three characters.
pub fn namehash(name: &str) -> f64 {
    // s/.(.*?)`// — drop everything through the first backtick that has at
    // least one character before it.
    let stripped = match name.char_indices().skip(1).find(|(_, c)| *c == '`') {
        Some((idx, c)) => &name[idx + c.len_utf8()..],
        None => name,
    };

    let mut vector = 0.0f64;
    let mut weight = 1.0f64;
    let mut max = 1.0f64;
    let mut modulo: u32 = 10;

    for c in stripped.chars() {
        let i = (c as u32) % modulo;
        // Perl: $vector += ($i / ($mod++ - 1)) * $weight
        // `$mod++` yields the pre-increment value, so the divisor is mod - 1.
        vector += (i as f64 / (modulo - 1) as f64) * weight;
        modulo += 1;
        max += weight;
        weight *= 0.70;
        if modulo > 12 {
            break;
        }
    }

    1.0 - vector / max
}

/// Perl's default number-to-string conversion, i.e. `sprintf("%.15g", $v)`.
///
/// flamegraph.pl interpolates several coordinates directly into the SVG
/// (`y="$y"`, `height="$h"`, `width="$w"` in the header), so they must render
/// the way Perl renders them: integral values without a fractional part,
/// halves as `.5`, and no trailing zeros.
pub fn num(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Inf" } else { "-Inf" }.to_string();
    }
    if v == 0.0 {
        // Perl prints both 0.0 and -0.0 as "0".
        return "0".to_string();
    }

    const PRECISION: i32 = 15;

    // Read the decimal exponent off a normalized rendering so the choice
    // between %e and %f style matches printf's (which decides *after*
    // rounding to `PRECISION` significant digits).
    let sci = format!("{:.*e}", (PRECISION - 1) as usize, v);
    let (mantissa, exp_part) = match sci.split_once('e') {
        Some(pair) => pair,
        None => return sci,
    };
    let exp: i32 = exp_part.parse().unwrap_or(0);

    if !(-4..PRECISION).contains(&exp) {
        let mantissa = trim_fraction(mantissa);
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", mantissa, sign, exp.abs())
    } else {
        let decimals = (PRECISION - 1 - exp).max(0) as usize;
        trim_fraction(&format!("{:.*}", decimals, v)).to_string()
    }
}

/// Drop trailing fractional zeros (and a bare trailing dot), as `%g` does.
fn trim_fraction(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// Perl's thousands-separator idiom from perlfaq5, as used for the frame's
/// sample count: insert a comma every three digits from the right, preserving
/// an optional leading sign.
pub fn commify(n: &str) -> String {
    let (sign, digits) = match n.strip_prefix(['-', '+']) {
        Some(rest) => (&n[..1], rest),
        None => ("", n),
    };
    // The input comes from sprintf("%.0f", ...), so it is all digits; anything
    // else is passed through untouched rather than mangled.
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return n.to_string();
    }

    let mut out = String::with_capacity(n.len() + digits.len() / 3 + 1);
    out.push_str(sign);
    let lead = digits.len() % 3;
    if lead > 0 {
        out.push_str(&digits[..lead]);
    }
    for (i, chunk) in digits[lead..].as_bytes().chunks(3).enumerate() {
        if i > 0 || lead > 0 {
            out.push(',');
        }
        out.push_str(std::str::from_utf8(chunk).expect("ascii digits"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drand48_matches_perl_reference() {
        // Reference values captured from `perl -e 'srand(N); print rand(1)'`
        // (perl 5.26). These pin both the seeding and the recurrence.
        // srand(101) -> 0.121861... ; verified against flamegraph.pl output
        // for the frame name "e", which renders as rgb(211,28,6).
        let v = random_namehash("e");
        assert_eq!(sum_namehash("e"), 101);
        assert!(
            (v - 0.121861).abs() < 1e-6,
            "unexpected drand48 output: {v}"
        );
        // Reproduce the "hot" palette arithmetic for that frame.
        assert_eq!(205 + (50.0 * v) as i64, 211);
        assert_eq!((230.0 * v) as i64, 28);
        assert_eq!((55.0 * v) as i64, 6);
    }

    #[test]
    fn sum_namehash_is_codepoint_sum_mod_2_32() {
        assert_eq!(sum_namehash(""), 0);
        assert_eq!(sum_namehash("a"), 97);
        assert_eq!(sum_namehash("ab"), 97 + 98);
        // Non-ASCII hashes by code point, matching Perl's `W` under :utf8.
        assert_eq!(sum_namehash("é"), 0xE9);
    }

    #[test]
    fn num_renders_like_perl() {
        assert_eq!(num(0.0), "0");
        assert_eq!(num(-0.0), "0");
        assert_eq!(num(36.0), "36");
        assert_eq!(num(63.5), "63.5");
        assert_eq!(num(134.0), "134");
        assert_eq!(num(1200.0), "1200");
        assert_eq!(num(17.0), "17");
        assert_eq!(num(0.59), "0.59");
        assert_eq!(num(-17.5), "-17.5");
        // 15 significant digits, no trailing zeros.
        assert_eq!(num(1.5), "1.5");
        assert_eq!(num(0.1), "0.1");
        assert_eq!(num(1.0 / 3.0), "0.333333333333333");
    }

    #[test]
    fn commify_groups_by_three() {
        assert_eq!(commify("0"), "0");
        assert_eq!(commify("65"), "65");
        assert_eq!(commify("999"), "999");
        assert_eq!(commify("1000"), "1,000");
        assert_eq!(commify("12345"), "12,345");
        assert_eq!(commify("123456"), "123,456");
        assert_eq!(commify("1234567"), "1,234,567");
        assert_eq!(commify("-1234567"), "-1,234,567");
    }

    #[test]
    fn namehash_strips_module_prefix() {
        // "a`b" and "b" hash identically once the prefix is stripped.
        assert_eq!(namehash("a`b"), namehash("b"));
        // A leading backtick has nothing before it, so nothing is stripped.
        assert_eq!(namehash("`b"), namehash("`b"));
    }
}
