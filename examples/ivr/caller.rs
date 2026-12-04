use std::borrow::Cow;
use std::str::FromStr;

use anyhow::{Result, ensure};
use sip_tapi_rs::call_service::valid_number;

#[derive(Clone, Debug)]
pub enum CallerRule {
    Exact(String),
    Range { first: String, last: String },
    Mask(String),
    Prefix(String),
}

impl FromStr for CallerRule {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        if let Some((first, last)) = value.split_once("..") {
            let first = normalize(first)?;
            let last = normalize(last)?;
            ensure!(
                first.len() == last.len() && first.starts_with('+') == last.starts_with('+'),
                "range endpoints must use the same number format and digit count"
            );
            ensure!(first <= last, "range start must precede or equal its end");
            Ok(Self::Range {
                first: first.into_owned(),
                last: last.into_owned(),
            })
        } else if let Some(prefix) = value.strip_suffix('*') {
            let prefix = international(prefix);
            let digits = prefix.strip_prefix('+').unwrap_or(&prefix);
            ensure!(
                (1..20).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()),
                "prefix must contain 1 to 19 digits and an optional + before *"
            );
            Ok(Self::Prefix(prefix.into_owned()))
        } else if value.contains('X') {
            let mask = international(value);
            ensure!(
                valid_number(&mask.replace('X', "0")),
                "use X to substitute a single digit in a number"
            );
            Ok(Self::Mask(mask.into_owned()))
        } else {
            Ok(Self::Exact(normalize(value)?.into_owned()))
        }
    }
}

pub fn allows(rules: &[CallerRule], caller: &str) -> bool {
    if rules.is_empty() {
        return true;
    }
    let Ok(caller) = normalize(caller) else {
        return false;
    };
    let caller = caller.as_ref();
    rules.iter().any(|rule| match rule {
        CallerRule::Exact(number) => caller == number,
        CallerRule::Range { first, last } => {
            caller.len() == first.len() && (first.as_str()..=last.as_str()).contains(&caller)
        }
        CallerRule::Mask(mask) => {
            caller.len() == mask.len()
                && caller.bytes().zip(mask.bytes()).all(|(digit, pattern)| {
                    digit == pattern || (pattern == b'X' && digit.is_ascii_digit())
                })
        }
        CallerRule::Prefix(prefix) => caller.len() > prefix.len() && caller.starts_with(prefix),
    })
}

fn normalize(value: &str) -> Result<Cow<'_, str>> {
    ensure!(
        valid_number(value),
        "expected a number with 3 to 20 digits and an optional +"
    );
    let number = international(value);
    ensure!(valid_number(&number), "incomplete international number");
    Ok(number)
}

fn international(value: &str) -> Cow<'_, str> {
    match value.strip_prefix("00") {
        Some(digits) => Cow::Owned(format!("+{digits}")),
        None => Cow::Borrowed(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_exact_numbers_and_inclusive_ranges() -> Result<()> {
        let rules = ["10005".parse()?, "0012025550100..+12025550199".parse()?];
        for caller in ["10005", "+12025550100", "0012025550110", "+12025550199"] {
            assert!(allows(&rules, caller), "expected to allow {caller}");
        }
        for caller in [
            "",
            "anonymous",
            "+12025550099",
            "+12025550200",
            "12025550100",
            "010005",
        ] {
            assert!(!allows(&rules, caller), "expected to reject {caller}");
        }
        assert!(allows(&[], ""));
        Ok(())
    }

    #[test]
    fn preserves_leading_zeroes_and_avoids_integer_overflow() -> Result<()> {
        let rules = [
            "0100..0199".parse()?,
            "99999999999999999998..99999999999999999999".parse()?,
        ];
        assert!(allows(&rules, "0100"));
        assert!(!allows(&rules, "100"));
        assert!(allows(&rules, "99999999999999999999"));
        Ok(())
    }

    #[test]
    fn masks_match_one_digit_per_x() -> Result<()> {
        let rules = ["02161555010X".parse()?];
        for caller in ["021615550100", "021615550109"] {
            assert!(allows(&rules, caller));
        }
        for caller in [
            "02161555010",
            "0216155501090",
            "021615550110",
            "+4921615550109",
        ] {
            assert!(!allows(&rules, caller));
        }
        Ok(())
    }

    #[test]
    fn prefixes_match_variable_length_suffixes() -> Result<()> {
        let rules = ["02161*".parse()?, "0049*".parse()?];
        for caller in [
            "021611",
            "021615550100",
            "+4921615550100",
            "004921615550100",
        ] {
            assert!(allows(&rules, caller));
        }
        for caller in ["02161", "021625550100", "+4321615550100", "4921615550100"] {
            assert!(!allows(&rules, caller));
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_rules() {
        for rule in [
            "",
            "anonymous",
            "12",
            "00",
            "0012",
            "12-345",
            "02161 5550100",
            "02161 555010X",
            "+49 *",
            "*",
            "*100",
            "021X*",
            "200..100",
            "100..+199",
            "100..1000",
            "100..",
            "100..110..120",
        ] {
            assert!(
                rule.parse::<CallerRule>().is_err(),
                "expected to reject {rule}"
            );
        }
    }
}
