//! Side-effect-free arithmetic for the platform-owned calculator tool.
//!
//! The model supplies an untrusted expression, so this is a small parser and
//! evaluator rather than `eval` or an external process. Basic arithmetic uses a
//! fixed-precision decimal; transcendental functions use `f64` and are rounded
//! back to the same text representation.

const MAX_EXPRESSION_BYTES: usize = 512;
const MAX_DECIMAL_SCALE: i32 = 18;
const MAX_COEFFICIENT_DIGITS: u32 = 34;
const MAX_POWER_EXPONENT: u64 = 1000;
const MAX_NESTING: usize = 64;
const MAX_FUNCTION_ARGS: usize = 4;

type CalcResult<T> = std::result::Result<T, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decimal {
    coeff: i128,
    scale: i32,
}

fn ten_pow(exp: u32) -> Option<i128> {
    if exp > 38 {
        None
    } else {
        10i128.checked_pow(exp)
    }
}

fn within_coefficient_limit(value: i128) -> bool {
    value.unsigned_abs() <= 10u128.pow(MAX_COEFFICIENT_DIGITS)
}

/// Divides by `10^places`, rounding halves away from zero.
fn round_div_pow10(value: i128, places: u32) -> Option<i128> {
    if value == 0 || places == 0 {
        return Some(value);
    }
    if places > 38 {
        return Some(0);
    }
    let divisor = ten_pow(places)?;
    let quotient = value / divisor;
    let remainder = value % divisor;
    if remainder == 0 {
        return Some(quotient);
    }
    let doubled = remainder.unsigned_abs().checked_mul(2)?;
    if doubled >= divisor.unsigned_abs() {
        if value < 0 {
            quotient.checked_sub(1)
        } else {
            quotient.checked_add(1)
        }
    } else {
        Some(quotient)
    }
}

impl Decimal {
    const fn zero() -> Self {
        Self { coeff: 0, scale: 0 }
    }

    const fn one() -> Self {
        Self { coeff: 1, scale: 0 }
    }

    fn normalize(mut coeff: i128, mut scale: i32) -> Option<Self> {
        if coeff == 0 {
            return Some(Self::zero());
        }
        if scale < 0 {
            coeff = coeff.checked_mul(ten_pow((-scale) as u32)?)?;
            scale = 0;
        }
        if scale > MAX_DECIMAL_SCALE {
            let places = (scale - MAX_DECIMAL_SCALE) as u32;
            coeff = round_div_pow10(coeff, places)?;
            if coeff == 0 {
                return Some(Self::zero());
            }
            scale = MAX_DECIMAL_SCALE;
        }
        while scale > 0 && coeff % 10 == 0 {
            coeff /= 10;
            scale -= 1;
        }
        if !within_coefficient_limit(coeff) {
            return None;
        }
        Some(Self { coeff, scale })
    }

    fn parse_number(src: &[u8], pos: &mut usize) -> CalcResult<Self> {
        let mut i = *pos;
        let mut coeff = 0i128;
        let mut digits = 0usize;
        let mut fractional_digits = 0i32;
        let mut dot = false;
        loop {
            match src.get(i) {
                Some(byte) if byte.is_ascii_digit() => {
                    coeff = coeff
                        .checked_mul(10)
                        .and_then(|value| value.checked_add(i128::from(byte - b'0')))
                        .ok_or_else(|| "number is out of range".to_string())?;
                    digits += 1;
                    if dot {
                        fractional_digits += 1;
                    }
                    i += 1;
                }
                Some(b'.') if !dot => {
                    dot = true;
                    i += 1;
                }
                _ => break,
            }
        }
        if digits == 0 {
            return Err("invalid number".to_string());
        }

        let mut exponent = 0i32;
        if matches!(src.get(i), Some(b'e' | b'E')) {
            i += 1;
            let negative = match src.get(i) {
                Some(b'+') => {
                    i += 1;
                    false
                }
                Some(b'-') => {
                    i += 1;
                    true
                }
                _ => false,
            };
            let exponent_start = i;
            let mut magnitude = 0i32;
            while let Some(byte) = src.get(i).filter(|byte| byte.is_ascii_digit()) {
                magnitude = magnitude
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(i32::from(byte - b'0')))
                    .filter(|value| *value <= 1000)
                    .ok_or_else(|| "number exponent is out of range".to_string())?;
                i += 1;
            }
            if i == exponent_start {
                return Err("invalid number: exponent has no digits".to_string());
            }
            exponent = if negative { -magnitude } else { magnitude };
        }

        let scale = fractional_digits
            .checked_sub(exponent)
            .ok_or_else(|| "number is out of range".to_string())?;
        let value = Self::normalize(coeff, scale)
            .ok_or_else(|| "number is out of range".to_string())?;
        *pos = i;
        Ok(value)
    }

    fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        if value == 0.0 {
            return Some(Self::zero());
        }
        let negative = value.is_sign_negative();
        let text = format!("{:.14e}", value.abs());
        let bytes = text.as_bytes();
        let mut pos = 0usize;
        let mut parsed = Self::parse_number(bytes, &mut pos).ok()?;
        if pos != bytes.len() {
            return None;
        }
        if negative {
            parsed.coeff = parsed.coeff.checked_neg()?;
        }
        Some(parsed)
    }

    fn to_f64(self) -> f64 {
        self.coeff as f64 / 10f64.powi(self.scale)
    }

    fn to_text(self) -> String {
        if self.scale == 0 {
            return self.coeff.to_string();
        }
        let negative = self.coeff < 0;
        let digits = self.coeff.unsigned_abs().to_string();
        let scale = self.scale as usize;
        let mut out = String::new();
        if negative {
            out.push('-');
        }
        if digits.len() <= scale {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', scale - digits.len()));
            out.push_str(&digits);
        } else {
            let split = digits.len() - scale;
            out.push_str(&digits[..split]);
            out.push('.');
            out.push_str(&digits[split..]);
        }
        out
    }

    fn neg(self) -> Option<Self> {
        Some(Self {
            coeff: self.coeff.checked_neg()?,
            scale: self.scale,
        })
    }

    fn abs(self) -> Option<Self> {
        Self::normalize(self.coeff.checked_abs()?, self.scale)
    }

    fn add(self, rhs: Self) -> Option<Self> {
        let scale = self.scale.max(rhs.scale);
        let left = self
            .coeff
            .checked_mul(ten_pow((scale - self.scale) as u32)?)?;
        let right = rhs
            .coeff
            .checked_mul(ten_pow((scale - rhs.scale) as u32)?)?;
        Self::normalize(left.checked_add(right)?, scale)
    }

    fn sub(self, rhs: Self) -> Option<Self> {
        let scale = self.scale.max(rhs.scale);
        let left = self
            .coeff
            .checked_mul(ten_pow((scale - self.scale) as u32)?)?;
        let right = rhs
            .coeff
            .checked_mul(ten_pow((scale - rhs.scale) as u32)?)?;
        Self::normalize(left.checked_sub(right)?, scale)
    }

    fn mul(self, rhs: Self) -> Option<Self> {
        let coeff = self.coeff.checked_mul(rhs.coeff)?;
        Self::normalize(coeff, self.scale + rhs.scale)
    }

    fn div(self, rhs: Self) -> Option<Self> {
        if rhs.coeff == 0 {
            return None;
        }
        // Prefer the most precise result; fall back to fewer fractional digits
        // only when an intermediate would overflow the fixed integer type.
        for target_scale in (0..=MAX_DECIMAL_SCALE).rev() {
            let shift = rhs.scale - self.scale + target_scale;
            let (numerator, denominator) = if shift >= 0 {
                let Some(factor) = ten_pow(shift as u32) else {
                    continue;
                };
                let Some(numerator) = self.coeff.checked_mul(factor) else {
                    continue;
                };
                (numerator, rhs.coeff)
            } else {
                let Some(factor) = ten_pow((-shift) as u32) else {
                    continue;
                };
                let Some(denominator) = rhs.coeff.checked_mul(factor) else {
                    continue;
                };
                (self.coeff, denominator)
            };
            let Some(rounded) = round_ratio(numerator, denominator) else {
                continue;
            };
            let Some(value) = Self::normalize(rounded, target_scale) else {
                continue;
            };
            return Some(value);
        }
        None
    }

    fn pow_int(self, exponent: i64) -> Option<Self> {
        let negative = exponent < 0;
        let mut remaining = exponent.unsigned_abs();
        let mut result = Self::one();
        let mut base = if negative { Self::one().div(self)? } else { self };
        while remaining > 0 {
            if remaining & 1 == 1 {
                result = result.mul(base)?;
            }
            remaining >>= 1;
            if remaining > 0 {
                base = base.mul(base)?;
            }
        }
        Some(result)
    }

    fn integer(self) -> Option<i64> {
        if self.scale != 0 {
            None
        } else {
            i64::try_from(self.coeff).ok()
        }
    }

    fn trunc(self) -> Option<Self> {
        if self.scale == 0 {
            return Some(self);
        }
        let divisor = ten_pow(self.scale as u32)?;
        Self::normalize(self.coeff / divisor, 0)
    }

    fn floor(self) -> Option<Self> {
        if self.scale == 0 {
            return Some(self);
        }
        let divisor = ten_pow(self.scale as u32)?;
        let mut quotient = self.coeff / divisor;
        if self.coeff < 0 && self.coeff % divisor != 0 {
            quotient = quotient.checked_sub(1)?;
        }
        Self::normalize(quotient, 0)
    }

    fn ceil(self) -> Option<Self> {
        if self.scale == 0 {
            return Some(self);
        }
        let divisor = ten_pow(self.scale as u32)?;
        let mut quotient = self.coeff / divisor;
        if self.coeff > 0 && self.coeff % divisor != 0 {
            quotient = quotient.checked_add(1)?;
        }
        Self::normalize(quotient, 0)
    }

    fn round_to(self, places: i64) -> Option<Self> {
        if places >= i64::from(MAX_DECIMAL_SCALE) {
            return Some(self);
        }
        if places >= 0 {
            let places = places as i32;
            if self.scale <= places {
                return Some(self);
            }
            let removed = (self.scale - places) as u32;
            let coeff = round_div_pow10(self.coeff, removed)?;
            return Self::normalize(coeff, places);
        }
        let places_after_zero = places.unsigned_abs();
        if places_after_zero > 38 {
            return Some(Self::zero());
        }
        let shift = i64::from(self.scale) - places;
        let shifted = round_div_pow10(self.coeff, shift as u32)?;
        let factor = ten_pow(places_after_zero as u32)?;
        Self::normalize(shifted.checked_mul(factor)?, 0)
    }
}

fn round_ratio(numerator: i128, denominator: i128) -> Option<i128> {
    if denominator == 0 {
        return None;
    }
    let quotient = numerator / denominator;
    let remainder = numerator % denominator;
    if remainder == 0 {
        return Some(quotient);
    }
    let doubled_remainder = remainder.unsigned_abs().checked_mul(2)?;
    let negative = (numerator < 0) != (denominator < 0);
    if doubled_remainder >= denominator.unsigned_abs() {
        if negative {
            quotient.checked_sub(1)
        } else {
            quotient.checked_add(1)
        }
    } else {
        Some(quotient)
    }
}

fn out_of_range<T>() -> CalcResult<T> {
    Err("result is out of range".to_string())
}

fn float_result(name: &str, value: f64) -> CalcResult<Decimal> {
    if !value.is_finite() {
        return Err(format!("{name}: result is not a finite number"));
    }
    Decimal::from_f64(value).ok_or_else(|| format!("{name}: result is out of range"))
}

fn expect_args(name: &str, args: &[Decimal], count: usize) -> CalcResult<()> {
    if args.len() == count {
        Ok(())
    } else {
        Err(format!(
            "{name} expects {count} argument(s), got {}",
            args.len()
        ))
    }
}

fn unary_float(name: &str, args: &[Decimal], apply: impl FnOnce(f64) -> f64) -> CalcResult<Decimal> {
    expect_args(name, args, 1)?;
    let input = args[0].to_f64();
    float_result(name, apply(input))
}

fn power(base: Decimal, exponent: Decimal) -> CalcResult<Decimal> {
    if exponent.scale == 0 {
        if let Ok(value) = i64::try_from(exponent.coeff) {
            if value.unsigned_abs() <= MAX_POWER_EXPONENT {
                if value < 0 && base.coeff == 0 {
                    return Err("division by zero in negative power".to_string());
                }
                return base.pow_int(value).map_or_else(out_of_range, Ok);
            }
        }
    }
    let base_float = base.to_f64();
    if base_float < 0.0 {
        return Err("fractional power of a negative number is not supported".to_string());
    }
    float_result("pow", base_float.powf(exponent.to_f64()))
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    nesting: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self {
            src,
            pos: 0,
            nesting: 0,
        }
    }

    fn error<T>(&self, message: impl AsRef<str>) -> CalcResult<T> {
        Err(format!("{} at position {}", message.as_ref(), self.pos + 1))
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.pos += 1;
        }
    }

    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> CalcResult<T>) -> CalcResult<T> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            self.nesting -= 1;
            return self.error("expression is nested too deeply");
        }
        let result = f(self);
        self.nesting -= 1;
        result
    }

    fn parse_expression(&mut self) -> CalcResult<Decimal> {
        let mut value = self.parse_term()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'+') => {
                    self.pos += 1;
                    let rhs = self.parse_term()?;
                    value = value.add(rhs).ok_or_else(|| "result is out of range".to_string())?;
                }
                Some(b'-') => {
                    self.pos += 1;
                    let rhs = self.parse_term()?;
                    value = value.sub(rhs).ok_or_else(|| "result is out of range".to_string())?;
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_term(&mut self) -> CalcResult<Decimal> {
        let mut value = self.parse_unary()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'*') => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    value = value.mul(rhs).ok_or_else(|| "result is out of range".to_string())?;
                }
                Some(b'/') => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    if rhs.coeff == 0 {
                        return self.error("division by zero");
                    }
                    value = value.div(rhs).ok_or_else(|| "result is out of range".to_string())?;
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_unary(&mut self) -> CalcResult<Decimal> {
        self.skip_ws();
        match self.peek() {
            Some(b'+') => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(b'-') => {
                self.pos += 1;
                let value = self.parse_unary()?;
                value.neg().ok_or_else(|| "result is out of range".to_string())
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> CalcResult<Decimal> {
        let base = self.parse_postfix()?;
        self.skip_ws();
        if self.peek() == Some(b'^') {
            self.pos += 1;
            let exponent = self.parse_unary()?;
            return power(base, exponent);
        }
        Ok(base)
    }

    fn parse_postfix(&mut self) -> CalcResult<Decimal> {
        let mut value = self.parse_primary()?;
        loop {
            self.skip_ws();
            if self.peek() == Some(b'%') {
                self.pos += 1;
                value = value
                    .div(Decimal {
                        coeff: 100,
                        scale: 0,
                    })
                    .ok_or_else(|| "result is out of range".to_string())?;
            } else {
                return Ok(value);
            }
        }
    }

    fn parse_primary(&mut self) -> CalcResult<Decimal> {
        self.skip_ws();
        let Some(byte) = self.peek() else {
            return self.error("unexpected end of expression");
        };
        match byte {
            b'(' => {
                self.pos += 1;
                let value = self.nested(|parser| parser.parse_expression())?;
                self.skip_ws();
                if self.peek() != Some(b')') {
                    return self.error("expected ')'");
                }
                self.pos += 1;
                Ok(value)
            }
            b'0'..=b'9' | b'.' => Decimal::parse_number(self.src, &mut self.pos)
                .map_err(|message| format!("{message} at position {}", self.pos + 1)),
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = self.pos;
                while self
                    .peek()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    self.pos += 1;
                }
                let name = String::from_utf8_lossy(&self.src[start..self.pos]).to_ascii_lowercase();
                self.skip_ws();
                if self.peek() == Some(b'(') {
                    self.pos += 1;
                    let args = self.nested(|parser| parser.parse_arguments())?;
                    return self.call_function(&name, &args);
                }
                match name.as_str() {
                    "pi" => Decimal::from_f64(std::f64::consts::PI)
                        .ok_or_else(|| "constant pi is out of range".to_string()),
                    "e" => Decimal::from_f64(std::f64::consts::E)
                        .ok_or_else(|| "constant e is out of range".to_string()),
                    _ => self.error(format!("unknown name '{name}'")),
                }
            }
            _ => self.error("unexpected character"),
        }
    }

    fn parse_arguments(&mut self) -> CalcResult<Vec<Decimal>> {
        let mut args = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b')') {
            self.pos += 1;
            return Ok(args);
        }
        loop {
            args.push(self.parse_expression()?);
            if args.len() > MAX_FUNCTION_ARGS {
                return self.error("too many function arguments");
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                }
                Some(b')') => {
                    self.pos += 1;
                    return Ok(args);
                }
                _ => return self.error("expected ',' or ')' in function call"),
            }
        }
    }

    fn call_function(&self, name: &str, args: &[Decimal]) -> CalcResult<Decimal> {
        match name {
            "sqrt" => {
                expect_args(name, args, 1)?;
                let input = args[0].to_f64();
                if input < 0.0 {
                    return Err("sqrt: argument must be non-negative".to_string());
                }
                float_result(name, input.sqrt())
            }
            "abs" => {
                expect_args(name, args, 1)?;
                args[0].abs().ok_or_else(|| "result is out of range".to_string())
            }
            "sin" => unary_float(name, args, f64::sin),
            "cos" => unary_float(name, args, f64::cos),
            "tan" => unary_float(name, args, f64::tan),
            "asin" => {
                expect_args(name, args, 1)?;
                let input = args[0].to_f64();
                if !(-1.0..=1.0).contains(&input) {
                    return Err("asin: argument must be between -1 and 1".to_string());
                }
                float_result(name, input.asin())
            }
            "acos" => {
                expect_args(name, args, 1)?;
                let input = args[0].to_f64();
                if !(-1.0..=1.0).contains(&input) {
                    return Err("acos: argument must be between -1 and 1".to_string());
                }
                float_result(name, input.acos())
            }
            "atan" => unary_float(name, args, f64::atan),
            "ln" => {
                expect_args(name, args, 1)?;
                let input = args[0].to_f64();
                if input <= 0.0 {
                    return Err("ln: argument must be positive".to_string());
                }
                float_result(name, input.ln())
            }
            "log10" => {
                expect_args(name, args, 1)?;
                let input = args[0].to_f64();
                if input <= 0.0 {
                    return Err("log10: argument must be positive".to_string());
                }
                float_result(name, input.log10())
            }
            "log2" => {
                expect_args(name, args, 1)?;
                let input = args[0].to_f64();
                if input <= 0.0 {
                    return Err("log2: argument must be positive".to_string());
                }
                float_result(name, input.log2())
            }
            "exp" => unary_float(name, args, f64::exp),
            "floor" => {
                expect_args(name, args, 1)?;
                args[0].floor().ok_or_else(|| "result is out of range".to_string())
            }
            "ceil" => {
                expect_args(name, args, 1)?;
                args[0].ceil().ok_or_else(|| "result is out of range".to_string())
            }
            "trunc" => {
                expect_args(name, args, 1)?;
                args[0].trunc().ok_or_else(|| "result is out of range".to_string())
            }
            "round" => {
                let places = match args {
                    [value] => {
                        let _ = value;
                        0
                    }
                    [value, digits] => {
                        let _ = value;
                        digits
                            .integer()
                            .ok_or_else(|| "round: digits must be an integer".to_string())?
                    }
                    _ => return Err("round expects 1 or 2 argument(s)".to_string()),
                };
                args[0]
                    .round_to(places)
                    .ok_or_else(|| "result is out of range".to_string())
            }
            "pow" => {
                expect_args(name, args, 2)?;
                power(args[0], args[1])
            }
            _ => Err(format!("unknown function '{name}'")),
        }
    }
}

/// Evaluates one arithmetic expression and returns its decimal text.
pub fn evaluate(expression: &str) -> CalcResult<String> {
    if expression.len() > MAX_EXPRESSION_BYTES {
        return Err(format!(
            "expression is too long ({} bytes, limit {MAX_EXPRESSION_BYTES})",
            expression.len()
        ));
    }
    if !expression.is_ascii() {
        return Err("expression contains unsupported characters; use ASCII digits and operators"
            .to_string());
    }
    let mut parser = Parser::new(expression.as_bytes());
    parser.skip_ws();
    if parser.pos == expression.len() {
        return Err("expression is empty".to_string());
    }
    let value = parser.parse_expression()?;
    parser.skip_ws();
    if parser.pos != expression.len() {
        return parser.error("unexpected character");
    }
    Ok(value.to_text())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(expression: &str) -> String {
        evaluate(expression).unwrap_or_else(|error| panic!("{expression}: {error}"))
    }

    #[test]
    fn respects_precedence_and_parentheses() {
        assert_eq!(eval("2 + 2 * 2"), "6");
        assert_eq!(eval("(2 + 2) * 2"), "8");
        assert_eq!(eval(" 10 - 6 / 2 "), "7");
        assert_eq!(eval("-2^2"), "-4");
        assert_eq!(eval("(-2)^2"), "4");
        assert_eq!(eval("2^3^2"), "512");
        assert_eq!(eval("2^-2"), "0.25");
        assert_eq!(eval("10 / 2 * 3"), "15");
    }

    #[test]
    fn arithmetic_is_decimal_without_binary_noise() {
        assert_eq!(eval("0.1 + 0.2"), "0.3");
        assert_eq!(eval("1.25 - 0.2"), "1.05");
        assert_eq!(eval("1.23 * 4.5"), "5.535");
        assert_eq!(eval("10 / 4"), "2.5");
        assert_eq!(eval("-10 / 4"), "-2.5");
        assert_eq!(eval("10 / -4"), "-2.5");
        assert_eq!(eval("1 / 3"), "0.333333333333333333");
        assert_eq!(eval("2 / 3"), "0.666666666666666667");
        assert_eq!(eval("1.20 + 0.300"), "1.5");
        assert_eq!(eval("-0"), "0");
        assert_eq!(eval("0.0000001 * 0.0000001"), "0.00000000000001");
        assert_eq!(eval("0.0000000001 * 0.0000000001"), "0");
        assert_eq!(eval("1.5e3 + 2"), "1502");
        assert_eq!(eval("2.5e-2"), "0.025");
    }

    #[test]
    fn percentage_is_a_postfix_operator() {
        assert_eq!(eval("50%"), "0.5");
        assert_eq!(eval("200 * 15%"), "30");
        assert_eq!(eval("100 + 10%"), "100.1");
    }

    #[test]
    fn supports_whitelisted_functions_and_constants() {
        assert_eq!(eval("sqrt(16)"), "4");
        assert_eq!(eval("abs(-2.5)"), "2.5");
        assert_eq!(eval("sin(0)"), "0");
        assert_eq!(eval("cos(0)"), "1");
        assert_eq!(eval("ln(e)"), "1");
        assert_eq!(eval("log10(1000)"), "3");
        assert_eq!(eval("log2(8)"), "3");
        assert_eq!(eval("exp(0)"), "1");
        assert_eq!(eval("floor(-2.1)"), "-3");
        assert_eq!(eval("ceil(-2.1)"), "-2");
        assert_eq!(eval("trunc(-2.9)"), "-2");
        assert_eq!(eval("round(2.567, 2)"), "2.57");
        assert_eq!(eval("round(1250, -2)"), "1300");
        assert_eq!(eval("round(-2.5)"), "-3");
        assert_eq!(eval("pow(2, 10)"), "1024");
        assert!(eval("sqrt(2)").starts_with("1.4142135623731"));
        assert!(eval("pi").starts_with("3.14159265358979"));
    }

    #[test]
    fn rejects_invalid_expressions_and_arithmetic_errors() {
        for expression in [
            "",
            "   ",
            "2 +",
            "(2 + 3",
            "2 + 3)",
            "2..3",
            "2e",
            "foo(2)",
            "foo + 1",
            "2(3 + 4)",
            "1 / 0",
            "0^-1",
            "sqrt(-1)",
            "ln(0)",
            "asin(2)",
            "(-8)^0.5",
            "10^40",
            "1e1000",
            "__import__('os').system('calc')",
        ] {
            assert!(evaluate(expression).is_err(), "{expression:?} must be rejected");
        }
        let long = "1+".repeat(MAX_EXPRESSION_BYTES);
        assert!(evaluate(&long).unwrap_err().contains("too long"));
        let nested = format!("{}1{}", "(".repeat(100), ")".repeat(100));
        assert!(evaluate(&nested).unwrap_err().contains("nested"));
    }
}
