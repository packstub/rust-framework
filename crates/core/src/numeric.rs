//! `laravel::numeric`, which the `laravel-rust` package documents.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{Add, AddAssign, Div, DivAssign, Mul, MulAssign, Neg, Sub, SubAssign};
use std::str::FromStr;

use bigdecimal::{BigDecimal, RoundingMode, ToPrimitive as _, Zero as _};
use serde::de::{self, Deserialize, Deserializer, Visitor};
use serde::ser::{Serialize, Serializer};

/// The largest absolute base-10 exponent accepted when parsing or deserializing a [`Decimal`].
pub const MAX_DECIMAL_EXPONENT: i64 = 1000;

/// The most mantissa digits accepted when parsing or deserializing a [`Decimal`].
pub const MAX_DECIMAL_DIGITS: usize = 1024;

/// An error returned when parsing or converting a [`Decimal`] fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ParseDecimalError {
    message: &'static str,
}

impl ParseDecimalError {
    const fn invalid() -> Self {
        Self {
            message: "invalid decimal",
        }
    }

    const fn exponent_out_of_range() -> Self {
        Self {
            message: "decimal exponent out of range",
        }
    }

    const fn too_many_digits() -> Self {
        Self {
            message: "decimal exceeds maximum digit count",
        }
    }

    const fn non_finite() -> Self {
        Self {
            message: "decimal must be finite",
        }
    }
}

/// Validates strict decimal text: optional leading sign, ASCII digits with at most one decimal
/// point (never underscores or a sign after `.`), at most [`MAX_DECIMAL_DIGITS`] mantissa digits,
/// and an optional base-10 exponent within `-MAX_DECIMAL_EXPONENT..=MAX_DECIMAL_EXPONENT`.
///
/// # Errors
///
/// Returns [`ParseDecimalError`] when the text is malformed, exceeds [`MAX_DECIMAL_DIGITS`], or
/// has an exponent outside `-MAX_DECIMAL_EXPONENT..=MAX_DECIMAL_EXPONENT`.
pub fn validate_decimal_text(text: &str) -> Result<(), ParseDecimalError> {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let mantissa = if let Some((mantissa, exponent)) = unsigned.split_once(['e', 'E']) {
        let exp_digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if exp_digits.is_empty() || !exp_digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ParseDecimalError::invalid());
        }
        let parsed = exponent
            .parse::<i64>()
            .map_err(|_| ParseDecimalError::exponent_out_of_range())?;
        if !(-MAX_DECIMAL_EXPONENT..=MAX_DECIMAL_EXPONENT).contains(&parsed) {
            return Err(ParseDecimalError::exponent_out_of_range());
        }
        mantissa
    } else {
        unsigned
    };

    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (integer.is_empty() && fraction.is_empty())
        || !integer.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ParseDecimalError::invalid());
    }

    if integer.len() + fraction.len() > MAX_DECIMAL_DIGITS {
        return Err(ParseDecimalError::too_many_digits());
    }

    Ok(())
}

/// Framework-only type name of the underlying `bigdecimal::BigDecimal` so validation can guard raw
/// `BigDecimal` fields alongside [`Decimal`].
pub fn bigdecimal_type_name() -> &'static str {
    std::any::type_name::<BigDecimal>()
}

/// Framework-only conversions between [`Decimal`] and `bigdecimal::BigDecimal`.
pub trait DecimalInternals {
    /// Returns the underlying `BigDecimal`.
    fn as_bigdecimal(&self) -> &BigDecimal;

    /// Wraps a `BigDecimal` from a database driver or internal generator.
    fn from_bigdecimal(value: BigDecimal) -> Self;

    /// Unwraps the underlying `BigDecimal`.
    fn into_bigdecimal(self) -> BigDecimal;
}

/// An exact arbitrary-precision decimal for money, rates, and other values where binary floats
/// would round.
///
/// A `Decimal` deserializes from a decimal string or a JSON number, and serializes as a string so
/// that clients keep its precision. Create one by parsing text rather than converting a float.
///
/// Laravel's request decoding keeps the exact numeric text for ordinary `Decimal` fields. If you
/// decode with Serde directly, or through `untagged` or `flatten`, which buffer the input, send
/// decimals as strings so they never pass through a float.
///
/// ```
/// use laravel::numeric::Decimal;
///
/// let amount: Decimal = "19.99".parse()?;
/// let fee: Decimal = "0.01".parse()?;
///
/// assert_eq!((amount + fee).to_string(), "20.00");
/// # Ok::<_, laravel::Error>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Decimal(BigDecimal);

impl DecimalInternals for Decimal {
    fn as_bigdecimal(&self) -> &BigDecimal {
        &self.0
    }

    fn from_bigdecimal(value: BigDecimal) -> Self {
        Self(value)
    }

    fn into_bigdecimal(self) -> BigDecimal {
        self.0
    }
}

impl Decimal {
    /// Returns a decimal rounded to `round_digits` fractional digits, with halves rounded away
    /// from zero (2.5 → 3, -2.5 → -3).
    #[must_use]
    pub fn round(&self, round_digits: i64) -> Self {
        Self(self.0.with_scale_round(round_digits, RoundingMode::HalfUp))
    }

    /// Returns a decimal rescaled to `new_scale` fractional digits.
    #[must_use]
    pub fn with_scale(&self, new_scale: i64) -> Self {
        Self(self.0.with_scale(new_scale))
    }

    /// Returns the absolute value of this decimal.
    #[must_use]
    pub fn abs(&self) -> Self {
        Self(self.0.abs())
    }

    /// Returns this decimal with trailing fractional zeros removed.
    #[must_use]
    pub fn normalized(&self) -> Self {
        Self(self.0.normalized())
    }

    /// Returns whether this decimal equals zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0.is_zero()
    }

    /// Returns whether this decimal has no non-zero fractional digits.
    #[must_use]
    pub fn is_integer(&self) -> bool {
        self.0.is_integer()
    }

    /// Returns the number of fractional digits represented by this decimal's scale.
    #[must_use]
    pub fn fractional_digit_count(&self) -> i64 {
        self.0.fractional_digit_count()
    }

    /// Converts this decimal to an `i64` by truncating any fractional part, returning `None` if it
    /// doesn't fit.
    #[must_use]
    pub fn to_i64(&self) -> Option<i64> {
        self.0.to_i64()
    }

    /// Converts this decimal to the nearest `f64`, returning `None` if it overflows.
    #[must_use]
    pub fn to_f64(&self) -> Option<f64> {
        self.0.to_f64()
    }
}

impl Hash for Decimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Hash normalized (sign, significant base-10 digits, scale) in O(digits) so extreme scales never OOM...
        let (int_val, scale) = self.0.as_bigint_and_scale();
        if int_val.is_zero() {
            0_u8.hash(state);
            return;
        }
        let (sign, digits) = int_val.to_radix_be(10);
        let trailing_zeros = digits.iter().rev().take_while(|&&digit| digit == 0).count();
        let significant = &digits[..digits.len() - trailing_zeros];
        let normalized_scale = i128::from(scale) - trailing_zeros as i128;
        let sign_tag: u8 = match sign {
            bigdecimal::num_bigint::Sign::Minus => 1,
            bigdecimal::num_bigint::Sign::NoSign => 0,
            bigdecimal::num_bigint::Sign::Plus => 2,
        };
        sign_tag.hash(state);
        significant.hash(state);
        normalized_scale.hash(state);
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // BigDecimal writes `0.0000001` as `1E-7`, so write plain digits whenever they parse back as a `Decimal`...
        if formatter.precision().is_some()
            || (self.0.is_zero() && self.0.fractional_digit_count() <= 0)
            || plain_digit_count(&self.0) > MAX_DECIMAL_DIGITS as u128
        {
            return self.0.fmt(formatter);
        }

        let plain = self.0.to_plain_string();
        match plain.strip_prefix('-') {
            Some(digits) => formatter.pad_integral(false, "", digits),
            None => formatter.pad_integral(true, "", &plain),
        }
    }
}

/// The mantissa digits `value` has when written without an exponent, counted as
/// [`validate_decimal_text`] counts them.
fn plain_digit_count(value: &BigDecimal) -> u128 {
    let digits = u128::from(value.digits());
    let scale = value.fractional_digit_count();

    if scale <= 0 {
        digits + u128::from(scale.unsigned_abs())
    } else {
        digits.max(u128::from(scale.unsigned_abs()) + 1)
    }
}

impl FromStr for Decimal {
    type Err = ParseDecimalError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        validate_decimal_text(text)?;
        BigDecimal::from_str(text)
            .map(Self)
            .map_err(|_| ParseDecimalError::invalid())
    }
}

impl Serialize for Decimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Decimal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DecimalVisitor;

        impl<'de> Visitor<'de> for DecimalVisitor {
            type Value = Decimal;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a number or decimal string")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                value.parse().map_err(de::Error::custom)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(Decimal::from(value))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(Decimal::from(value))
            }

            fn visit_i128<E: de::Error>(self, value: i128) -> Result<Self::Value, E> {
                Ok(Decimal::from(value))
            }

            fn visit_u128<E: de::Error>(self, value: u128) -> Result<Self::Value, E> {
                Ok(Decimal::from(value))
            }

            fn visit_f32<E: de::Error>(self, value: f32) -> Result<Self::Value, E> {
                Decimal::try_from(value).map_err(de::Error::custom)
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                // Parse the shortest text that round-trips, so JSON `19.99` isn't the float's binary expansion...
                value.to_string().parse().map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(DecimalVisitor)
    }
}

macro_rules! from_int {
    ($($kind:ty),+ $(,)?) => {
        $(
            impl From<$kind> for Decimal {
                fn from(value: $kind) -> Self {
                    Self(BigDecimal::from(value))
                }
            }
        )+
    };
}

from_int!(i8, i16, i32, i64, i128, u8, u16, u32, u64, u128);

impl From<isize> for Decimal {
    fn from(value: isize) -> Self {
        Self(BigDecimal::from(value as i64))
    }
}

impl From<usize> for Decimal {
    fn from(value: usize) -> Self {
        Self(BigDecimal::from(value as u64))
    }
}

macro_rules! from_float {
    ($($kind:ty),+ $(,)?) => {
        $(
            impl TryFrom<$kind> for Decimal {
                type Error = ParseDecimalError;

                fn try_from(value: $kind) -> Result<Self, Self::Error> {
                    if !value.is_finite() {
                        return Err(ParseDecimalError::non_finite());
                    }
                    BigDecimal::try_from(value)
                        .map(Self)
                        .map_err(|_| ParseDecimalError::invalid())
                }
            }
        )+
    };
}

from_float!(f32, f64);

macro_rules! impl_binary_op {
    ($trait:ident, $method:ident, $assign_trait:ident, $assign_method:ident) => {
        impl $trait for Decimal {
            type Output = Self;

            fn $method(self, rhs: Self) -> Self::Output {
                Self(self.0.$method(rhs.0))
            }
        }

        impl $trait<&Self> for Decimal {
            type Output = Self;

            fn $method(self, rhs: &Self) -> Self::Output {
                Self(self.0.$method(&rhs.0))
            }
        }

        impl $trait<Decimal> for &Decimal {
            type Output = Decimal;

            fn $method(self, rhs: Decimal) -> Self::Output {
                Decimal((&self.0).$method(rhs.0))
            }
        }

        impl $trait<&Decimal> for &Decimal {
            type Output = Decimal;

            fn $method(self, rhs: &Decimal) -> Self::Output {
                Decimal((&self.0).$method(&rhs.0))
            }
        }

        impl $assign_trait for Decimal {
            fn $assign_method(&mut self, rhs: Self) {
                self.0 = (&self.0).$method(rhs.0);
            }
        }

        impl $assign_trait<&Self> for Decimal {
            fn $assign_method(&mut self, rhs: &Self) {
                self.0 = (&self.0).$method(&rhs.0);
            }
        }
    };
}

impl_binary_op!(Add, add, AddAssign, add_assign);
impl_binary_op!(Sub, sub, SubAssign, sub_assign);
impl_binary_op!(Mul, mul, MulAssign, mul_assign);
impl_binary_op!(Div, div, DivAssign, div_assign);

impl Neg for Decimal {
    type Output = Self;

    fn neg(self) -> Self::Output {
        Self(-self.0)
    }
}

impl Neg for &Decimal {
    type Output = Decimal;

    fn neg(self) -> Self::Output {
        Decimal(-&self.0)
    }
}

impl std::iter::Sum for Decimal {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        Self(iter.map(|value| value.0).sum())
    }
}

impl<'a> std::iter::Sum<&'a Self> for Decimal {
    fn sum<I: Iterator<Item = &'a Self>>(iter: I) -> Self {
        Self(iter.map(|value| &value.0).sum())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::hash::{DefaultHasher, Hash, Hasher};

    use bigdecimal::BigDecimal;

    use super::{Decimal, DecimalInternals, validate_decimal_text};

    fn hash_of(value: &Decimal) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn round_rounds_halves_away_from_zero() {
        let cases = [
            ("2.5", 0, "3"),
            ("-2.5", 0, "-3"),
            ("3.5", 0, "4"),
            ("1.005", 2, "1.01"),
            ("1.004", 2, "1.00"),
            ("19.995", 2, "20.00"),
        ];

        for (value, digits, expected) in cases {
            let rounded = value.parse::<Decimal>().unwrap().round(digits);
            assert_eq!(
                rounded,
                expected.parse::<Decimal>().unwrap(),
                "{value} rounded to {digits} digits"
            );
        }
    }

    #[test]
    fn hash_matches_equality_and_handles_extreme_scales_without_oom() {
        let a: Decimal = "10".parse().unwrap();
        let b: Decimal = "10.000".parse().unwrap();
        let c: Decimal = "1e1".parse().unwrap();
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert_eq!(hash_of(&a), hash_of(&b));
        assert_eq!(hash_of(&b), hash_of(&c));

        let z1: Decimal = "0".parse().unwrap();
        let z2: Decimal = "-0.000".parse().unwrap();
        let z3: Decimal = "0e500".parse().unwrap();
        assert_eq!(z1, z2);
        assert_eq!(z2, z3);
        assert_eq!(hash_of(&z1), hash_of(&z2));
        assert_eq!(hash_of(&z2), hash_of(&z3));

        // Even an externally constructed extreme-scale BigDecimal hashes in O(digits) without OOM...
        let extreme_pos = Decimal::from_bigdecimal(BigDecimal::new(1.into(), -i64::MAX));
        let extreme_neg = Decimal::from_bigdecimal(BigDecimal::new(1.into(), i64::MAX));
        let extreme_min = Decimal::from_bigdecimal(BigDecimal::new(1.into(), i64::MIN));
        let mut set = HashSet::new();
        assert!(set.insert(extreme_pos.clone()));
        assert!(set.insert(extreme_neg));
        assert!(set.insert(extreme_min));
        assert!(!set.insert(extreme_pos));
    }

    #[test]
    fn json_numbers_deserialize_to_the_decimal_they_spell() {
        for (json, expected) in [
            ("19.99", "19.99"),
            ("0.1", "0.1"),
            ("-1234.5678", "-1234.5678"),
            ("1e-7", "0.0000001"),
            ("5e-324", "5e-324"),
            ("1.7976931348623157e308", "1.7976931348623157e308"),
        ] {
            let decoded: Decimal = serde_json::from_str(json).unwrap();
            assert_eq!(decoded, expected.parse::<Decimal>().unwrap(), "{json}");
        }
    }

    #[test]
    fn displays_and_serializes_plain_digits_instead_of_an_exponent() {
        for (text, plain) in [
            ("0.0000001", "0.0000001"),
            ("0.0000001000", "0.0000001000"),
            ("-5e-7", "-0.0000005"),
            ("1e20", "100000000000000000000"),
            ("0e500", "0"),
            ("-0.000", "0.000"),
            ("19.99", "19.99"),
        ] {
            let value: Decimal = text.parse().unwrap();
            assert_eq!(value.to_string(), plain, "{text}");
            assert_eq!(serde_json::to_string(&value).unwrap(), format!("\"{plain}\""), "{text}");
            assert_eq!(plain.parse::<Decimal>().unwrap(), value, "{text}");
        }

        let negative: Decimal = "-0.0000001".parse().unwrap();
        assert_eq!(format!("{negative:>12}"), "  -0.0000001");
        assert_eq!(format!("{:+}", negative.abs()), "+0.0000001");
        assert_eq!(format!("{negative:.8}"), "-0.00000010");

        for text in ["1e-1000", "1e1000", "-1.5e-999"] {
            let value: Decimal = text.parse().unwrap();
            let plain = value.to_string();
            assert!(!plain.contains(['e', 'E']), "{text}");
            assert_eq!(plain.parse::<Decimal>().unwrap(), value, "{text}");
        }

        // Digits that would not parse back, or that an extreme scale would make unbounded, keep the exponent...
        let long: Decimal = format!("1.{}e-1000", "1".repeat(100)).parse().unwrap();
        assert_eq!(long.to_string().parse::<Decimal>().unwrap(), long);
        let extreme = Decimal::from_bigdecimal(BigDecimal::new(1.into(), i64::MAX));
        assert_eq!(extreme.to_string(), "1E-9223372036854775807");
    }

    #[test]
    fn zero_keeps_its_scale_like_non_zero_values() {
        for (text, expected) in [
            ("0.00", "0.00"),
            ("0.0", "0.0"),
            ("-0.00", "0.00"),
            ("+0.00", "0.00"),
            (".00", "0.00"),
            ("0", "0"),
            ("-0", "0"),
            ("0e-3", "0.000"),
            ("0e500", "0"),
            ("0.000000000000000000000000000000", "0.000000000000000000000000000000"),
        ] {
            let value: Decimal = text.parse().unwrap();
            assert_eq!(value.to_string(), expected, "{text}");
            assert_eq!(
                serde_json::to_string(&value).unwrap(),
                format!("\"{expected}\""),
                "{text}"
            );
            assert_eq!(expected.parse::<Decimal>().unwrap(), value, "{text}");
        }

        let price: Decimal = "3.00".parse().unwrap();
        assert_eq!((&price - &price).to_string(), "0.00");
        assert_eq!((&price * Decimal::from(0)).to_string(), "0.00");
        assert_eq!(Decimal::default().to_string(), "0");
        assert_eq!(Decimal::from(0).with_scale(2).to_string(), "0.00");
        assert_eq!("0.004".parse::<Decimal>().unwrap().round(2).to_string(), "0.00");

        let zero: Decimal = "0.00".parse().unwrap();
        assert_eq!(format!("{zero:>6}"), "  0.00");
        assert_eq!(format!("{zero:+}"), "+0.00");
        assert_eq!(format!("{zero:.1}"), "0.0");
        assert_eq!(format!("{zero:.3}"), "0.000");

        let unbounded = Decimal::from_bigdecimal(BigDecimal::new(0.into(), 5000));
        assert_eq!(unbounded.to_string(), "0");
    }

    #[test]
    fn strict_grammar_rejects_malformed_and_unbounded_inputs() {
        for valid in [
            "0", "19.99", "-0.5", "+.5", "5.", "1e309", "10e308", "1e1000", "1e-1000",
        ] {
            assert!(validate_decimal_text(valid).is_ok(), "expected valid: {valid}");
            assert!(valid.parse::<Decimal>().is_ok(), "expected parse ok: {valid}");
        }

        for invalid in [
            "",
            " ",
            " 1",
            "1 ",
            ".",
            ".+5",
            ".-5",
            "1_000",
            "1.0_0",
            "1e1_0",
            "1e1001",
            "1e-1001",
            "1e9223372036854775807",
            "1e9223372036854775808",
            "1e-9223372036854775808",
            &"9".repeat(1025),
        ] {
            assert!(validate_decimal_text(invalid).is_err(), "expected invalid: {invalid}");
            assert!(invalid.parse::<Decimal>().is_err(), "expected parse err: {invalid}");
            let json = serde_json::to_string(invalid).unwrap();
            assert!(
                serde_json::from_str::<Decimal>(&json).is_err(),
                "expected serde err: {invalid}"
            );
        }
    }
}
