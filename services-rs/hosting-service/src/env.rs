//! Settings read the way the TypeScript service read them.
use wisp_runtime::Env;

/// A variable's value, with unset and empty the same.
pub fn value<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// An integer setting within `range`: the fallback when it is unset, malformed or out of it.
pub fn bounded_integer(env: &Env, name: &str, fallback: u64, range: (u64, u64)) -> u64 {
    wisp_runtime::bounded_integer(value(env, name), fallback, range.0, range.1)
}
