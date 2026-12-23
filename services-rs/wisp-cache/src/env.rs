//! Settings read the way the TypeScript service read them, so existing deployments keep their meaning.

use wisp_runtime::Env;

/// `Number(value)` when it is a safe integer within `min..=max`, else the fallback.
pub(crate) fn bounded(value: Option<&String>, fallback: u64, min: u64, max: u64) -> u64 {
    wisp_runtime::bounded_integer(value.map(String::as_str), fallback, min, max)
}

pub(crate) fn positive(env: &Env, name: &str, fallback: u64) -> u64 {
    bounded(env.get(name), fallback, 1, u64::MAX)
}

/// `Number.parseInt(value, 10)` when positive: leading digits count, whatever follows them.
pub(crate) fn leading_positive(env: &Env, name: &str, fallback: u64) -> u64 {
    let Some(value) = env.get(name) else {
        return fallback;
    };
    let value = value.trim_start();
    let value = value.strip_prefix('+').unwrap_or(value);
    let end = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    value[..end]
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or(fallback)
}

pub(crate) fn non_empty<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_follow_javascript_rules() {
        let read = |v: &str| bounded(Some(&v.to_owned()), 7, 1, 100);
        assert_eq!(
            [read("12"), read(" 12 "), read("1e1"), read("12.0")],
            [12, 12, 10, 12]
        );
        for bad in ["", "x", "1.5", "0", "101", "-3", "inf", "NaN", "12px"] {
            assert_eq!(read(bad), 7, "{bad:?}");
        }
        let env = Env::from([("A".into(), "12px".into()), ("B".into(), "-1".into())]);
        assert_eq!(leading_positive(&env, "A", 5), 12);
        assert_eq!(leading_positive(&env, "B", 5), 5);
        assert_eq!(leading_positive(&env, "C", 5), 5);
    }
}
